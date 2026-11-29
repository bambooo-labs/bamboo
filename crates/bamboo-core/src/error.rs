// SPDX-License-Identifier: Elastic-2.0
//! Unified error type for every `bamboo` crate.

use thiserror::Error;

/// Result alias used across the workspace.
pub type Result<T, E = BambooError> = std::result::Result<T, E>;

/// Every failure mode surfaced by `bamboo`.
///
/// Variants carry human-readable context; [`BambooError::code`] returns a stable
/// machine-readable code used by the gateway wire protocol.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum BambooError {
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
    /// Too many requests from one client; retry after a short wait.
    #[error("rate limited: {0}")]
    RateLimited(String),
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

impl BambooError {
    /// Stable, machine-readable error code.
    pub fn code(&self) -> &'static str {
        match self {
            BambooError::InvalidId(_) => "INVALID_ID",
            BambooError::InvalidIdempotencyKey(_) => "INVALID_IDEMPOTENCY_KEY",
            BambooError::InvalidKey(_) => "INVALID_KEY",
            BambooError::Codec(_) => "CODEC",
            BambooError::Config(_) => "CONFIG",
            BambooError::Storage(_) => "STORAGE",
            BambooError::Precondition(_) => "PRECONDITION",
            BambooError::LeaseHeld { .. } => "LEASE_HELD",
            BambooError::Fenced(_) => "FENCED",
            BambooError::ImmutableIdentifier(_) => "IMMUTABLE_IDENTIFIER",
            BambooError::Syntax { .. } => "SYNTAX",
            BambooError::Plan(_) => "PLAN",
            BambooError::LiteralPolicy(_) => "LITERAL_POLICY",
            BambooError::Type(_) => "TYPE",
            BambooError::Unauthenticated(_) => "UNAUTHENTICATED",
            BambooError::Forbidden(_) => "FORBIDDEN",
            BambooError::ResourceLimit(_) => "RESOURCE_LIMIT",
            BambooError::RateLimited(_) => "RATE_LIMITED",
            BambooError::Timeout(_) => "TIMEOUT",
            BambooError::OutcomeUnknown(_) => "OUTCOME_UNKNOWN",
            BambooError::NotFound(_) => "NOT_FOUND",
            BambooError::Constraint(_) => "CONSTRAINT",
            BambooError::InvalidArgument(_) => "INVALID_ARGUMENT",
            BambooError::Unavailable(_) => "UNAVAILABLE",
            BambooError::Internal(_) => "INTERNAL",
        }
    }

    /// Whether a client may safely retry the same request (with the same
    /// idempotency key for writes).
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            BambooError::OutcomeUnknown(_)
                | BambooError::Unavailable(_)
                | BambooError::Fenced(_)
                | BambooError::LeaseHeld { .. }
                | BambooError::Timeout(_)
                | BambooError::RateLimited(_)
        )
    }

    /// The error's payload without the human-readable prefix added by
    /// `Display`. This is what crosses the gateway ↔ engine boundary next to
    /// [`BambooError::code`], so that [`BambooError::from_code`] can rebuild the
    /// same error (sending `to_string()` instead doubled the prefix on every
    /// hop, e.g. `invalid object id: invalid object id: …`).
    pub fn detail(&self) -> String {
        match self {
            BambooError::InvalidId(m)
            | BambooError::InvalidIdempotencyKey(m)
            | BambooError::InvalidKey(m)
            | BambooError::Codec(m)
            | BambooError::Config(m)
            | BambooError::Storage(m)
            | BambooError::Precondition(m)
            | BambooError::Fenced(m)
            | BambooError::ImmutableIdentifier(m)
            | BambooError::Plan(m)
            | BambooError::LiteralPolicy(m)
            | BambooError::Type(m)
            | BambooError::Unauthenticated(m)
            | BambooError::Forbidden(m)
            | BambooError::ResourceLimit(m)
            | BambooError::RateLimited(m)
            | BambooError::OutcomeUnknown(m)
            | BambooError::NotFound(m)
            | BambooError::Constraint(m)
            | BambooError::InvalidArgument(m)
            | BambooError::Unavailable(m)
            | BambooError::Internal(m) => m.clone(),
            BambooError::Syntax {
                line,
                column,
                message,
            } => format!("{line}:{column}: {message}"),
            BambooError::Timeout(ms) => ms.to_string(),
            BambooError::LeaseHeld { .. } => self.to_string(),
        }
    }

    /// Reconstruct an error from its wire code and [`BambooError::detail`]
    /// (used by remote gateway/engine hops so error classes survive the
    /// network boundary). `LEASE_HELD` comes back as `Unavailable`, which is
    /// equally retryable.
    pub fn from_code(code: &str, message: String) -> BambooError {
        match code {
            "INVALID_ID" => BambooError::InvalidId(message),
            "INVALID_IDEMPOTENCY_KEY" => BambooError::InvalidIdempotencyKey(message),
            "INVALID_KEY" => BambooError::InvalidKey(message),
            "CODEC" => BambooError::Codec(message),
            "CONFIG" => BambooError::Config(message),
            "STORAGE" => BambooError::Storage(message),
            "PRECONDITION" => BambooError::Precondition(message),
            "FENCED" => BambooError::Fenced(message),
            "IMMUTABLE_IDENTIFIER" => BambooError::ImmutableIdentifier(message),
            "SYNTAX" => parse_syntax_detail(&message).unwrap_or(BambooError::Syntax {
                line: 0,
                column: 0,
                message,
            }),
            "PLAN" => BambooError::Plan(message),
            "LITERAL_POLICY" => BambooError::LiteralPolicy(message),
            "TYPE" => BambooError::Type(message),
            "UNAUTHENTICATED" => BambooError::Unauthenticated(message),
            "FORBIDDEN" => BambooError::Forbidden(message),
            "RESOURCE_LIMIT" => BambooError::ResourceLimit(message),
            "RATE_LIMITED" => BambooError::RateLimited(message),
            "TIMEOUT" => BambooError::Timeout(message.trim().parse().unwrap_or(0)),
            "OUTCOME_UNKNOWN" => BambooError::OutcomeUnknown(message),
            "NOT_FOUND" => BambooError::NotFound(message),
            "CONSTRAINT" => BambooError::Constraint(message),
            "INVALID_ARGUMENT" => BambooError::InvalidArgument(message),
            "UNAVAILABLE" | "LEASE_HELD" => BambooError::Unavailable(message),
            _ => BambooError::Internal(message),
        }
    }
}

/// Parse the `line:column: message` form produced by [`BambooError::detail`].
fn parse_syntax_detail(s: &str) -> Option<BambooError> {
    let (pos, message) = s.split_once(": ")?;
    let (line, column) = pos.split_once(':')?;
    Some(BambooError::Syntax {
        line: line.parse().ok()?,
        column: column.parse().ok()?,
        message: message.to_string(),
    })
}

impl From<bincode::Error> for BambooError {
    fn from(e: bincode::Error) -> Self {
        BambooError::Codec(e.to_string())
    }
}

impl From<serde_json::Error> for BambooError {
    fn from(e: serde_json::Error) -> Self {
        BambooError::Codec(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// One instance of every variant. The `match` below stops compiling when
    /// a variant is added, forcing this list (and the tests) to be updated.
    fn all() -> Vec<BambooError> {
        let v = vec![
            BambooError::InvalidId("x".into()),
            BambooError::InvalidIdempotencyKey("x".into()),
            BambooError::InvalidKey("x".into()),
            BambooError::Codec("x".into()),
            BambooError::Config("x".into()),
            BambooError::Storage("x".into()),
            BambooError::Precondition("x".into()),
            BambooError::LeaseHeld {
                partition: "p".into(),
                holder: "h".into(),
                expires_at_ms: 5,
            },
            BambooError::Fenced("x".into()),
            BambooError::ImmutableIdentifier("x".into()),
            BambooError::Syntax {
                line: 3,
                column: 14,
                message: "expected `)`: got `]`".into(),
            },
            BambooError::Plan("x".into()),
            BambooError::LiteralPolicy("x".into()),
            BambooError::Type("x".into()),
            BambooError::Unauthenticated("x".into()),
            BambooError::Forbidden("x".into()),
            BambooError::ResourceLimit("x".into()),
            BambooError::Timeout(30_000),
            BambooError::OutcomeUnknown("x".into()),
            BambooError::NotFound("x".into()),
            BambooError::Constraint("x".into()),
            BambooError::InvalidArgument("x".into()),
            BambooError::Unavailable("x".into()),
            BambooError::RateLimited("x".into()),
            BambooError::Internal("x".into()),
        ];
        for e in &v {
            match e {
                BambooError::InvalidId(_)
                | BambooError::InvalidIdempotencyKey(_)
                | BambooError::InvalidKey(_)
                | BambooError::Codec(_)
                | BambooError::Config(_)
                | BambooError::Storage(_)
                | BambooError::Precondition(_)
                | BambooError::LeaseHeld { .. }
                | BambooError::Fenced(_)
                | BambooError::ImmutableIdentifier(_)
                | BambooError::Syntax { .. }
                | BambooError::Plan(_)
                | BambooError::LiteralPolicy(_)
                | BambooError::Type(_)
                | BambooError::Unauthenticated(_)
                | BambooError::Forbidden(_)
                | BambooError::ResourceLimit(_)
                | BambooError::RateLimited(_)
                | BambooError::Timeout(_)
                | BambooError::OutcomeUnknown(_)
                | BambooError::NotFound(_)
                | BambooError::Constraint(_)
                | BambooError::InvalidArgument(_)
                | BambooError::Unavailable(_)
                | BambooError::Internal(_) => {}
            }
        }
        v
    }

    #[test]
    fn codes_are_unique_and_screaming_snake_case() {
        let all = all();
        let codes: HashSet<&str> = all.iter().map(BambooError::code).collect();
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
            .map(BambooError::code)
            .collect();
        assert_eq!(
            retryable,
            HashSet::from([
                "RATE_LIMITED",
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
            let back = BambooError::from_code(e.code(), e.detail());
            match &e {
                // Deliberately collapsed: clients only need "retry later".
                BambooError::LeaseHeld { .. } => {
                    assert_eq!(back.code(), "UNAVAILABLE");
                    assert_eq!(back.to_string(), format!("unavailable: {e}"));
                }
                _ => assert_eq!(back, e),
            }
            assert_eq!(back.is_retryable(), e.is_retryable(), "{e:?}");
            // And it is stable across further hops (no prefix doubling).
            let again = BambooError::from_code(back.code(), back.detail());
            assert_eq!(again, back, "{e:?}");
        }
    }

    #[test]
    fn detail_omits_the_display_prefix() {
        assert_eq!(BambooError::InvalidId("abc".into()).detail(), "abc");
        assert_eq!(
            BambooError::InvalidId("abc".into()).to_string(),
            "invalid object id: abc"
        );
        assert_eq!(BambooError::Timeout(250).detail(), "250");
        let s = BambooError::Syntax {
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
            BambooError::from_code("SOMETHING_NEW", "m".into()),
            BambooError::Internal("m".into())
        );
        assert_eq!(BambooError::from_code("", "m".into()).code(), "INTERNAL");
        // Lower-case codes are not ours.
        assert_eq!(
            BambooError::from_code("syntax", "m".into()).code(),
            "INTERNAL"
        );
        assert_eq!(
            BambooError::from_code("TIMEOUT", "soon".into()),
            BambooError::Timeout(0)
        );
        // A syntax message without a position keeps the whole text.
        assert_eq!(
            BambooError::from_code("SYNTAX", "no position".into()),
            BambooError::Syntax {
                line: 0,
                column: 0,
                message: "no position".into()
            }
        );
        assert_eq!(
            BambooError::from_code("SYNTAX", "a:b: c".into()),
            BambooError::Syntax {
                line: 0,
                column: 0,
                message: "a:b: c".into()
            }
        );
    }

    #[test]
    fn serialization_errors_become_codec_errors() {
        let e: BambooError = serde_json::from_str::<u8>("nope").unwrap_err().into();
        assert_eq!(e.code(), "CODEC");
        let e: BambooError = bincode::deserialize::<String>(&[1]).unwrap_err().into();
        assert_eq!(e.code(), "CODEC");
        assert!(!e.is_retryable());
    }

    #[test]
    fn messages_carry_context() {
        let e = BambooError::LeaseHeld {
            partition: "part-01".into(),
            holder: "writer-0".into(),
            expires_at_ms: 42,
        };
        assert_eq!(
            e.to_string(),
            "lease for partition `part-01` is held by `writer-0` until 42"
        );
        assert!(BambooError::OutcomeUnknown("x".into())
            .to_string()
            .contains("same idempotency key"));
    }
}
