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

    /// Reconstruct an error from its wire code and message (used by remote
    /// gateway/engine hops so error classes survive the network boundary).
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
            "SYNTAX" => OgmError::Syntax {
                line: 0,
                column: 0,
                message,
            },
            "PLAN" => OgmError::Plan(message),
            "LITERAL_POLICY" => OgmError::LiteralPolicy(message),
            "TYPE" => OgmError::Type(message),
            "UNAUTHENTICATED" => OgmError::Unauthenticated(message),
            "FORBIDDEN" => OgmError::Forbidden(message),
            "RESOURCE_LIMIT" => OgmError::ResourceLimit(message),
            "TIMEOUT" => OgmError::Timeout(0),
            "OUTCOME_UNKNOWN" => OgmError::OutcomeUnknown(message),
            "NOT_FOUND" => OgmError::NotFound(message),
            "CONSTRAINT" => OgmError::Constraint(message),
            "INVALID_ARGUMENT" => OgmError::InvalidArgument(message),
            "UNAVAILABLE" | "LEASE_HELD" => OgmError::Unavailable(message),
            _ => OgmError::Internal(message),
        }
    }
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
