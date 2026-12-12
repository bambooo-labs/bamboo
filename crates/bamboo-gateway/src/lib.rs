// SPDX-License-Identifier: Elastic-2.0
//! `bamboo-gateway`: the stateless Gateway (HTTP/2 JSON + gRPC), engine-role gRPC
//! service, authentication and partition routing.
//!
//! * [`auth`]   — bearer tokens → principal + scopes
//! * [`router`] — writer discovery via leases, `xxh3` rendezvous reader
//!   affinity with failover, cross-partition fan-out
//! * [`grpc`]   — tonic `bamboo.v1.Bamboo` service (SDK-facing and engine-facing)
//! * [`http`]   — axum `POST /v1/cypher`, `POST /v1/recall`, `GET /v1/health`, `GET /v1/metrics`
//! * [`context`] — prompt-ready recall: one cited `<memory>` block
//! * [`remember`] — text-only writes, embedded on the server
//! * [`mcp`]    — Model Context Protocol tools `recall` and `remember`
//! * [`tls`]    — built-in HTTPS
//! * [`oauth`]  — OAuth 2.1 sign-in for remote MCP clients
//! * [`users`]  — people, password sign-in and console sessions
//! * [`audit`]  — security events for the audit trail, and alerts
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::todo,
    clippy::unimplemented
)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod admin;
pub mod audit;
pub mod auth;
pub mod context;
pub mod grpc;
pub mod http;
pub mod limit;
pub mod mcp;
pub mod metrics;
pub mod oauth;
pub mod oidc;
pub mod remember;
pub mod router;
pub mod service;
pub mod suggest;
pub mod tls;
pub mod users;

/// Generated protobuf/gRPC types for `bamboo.v1`.
#[allow(clippy::all, clippy::pedantic, missing_docs, unreachable_pub)]
pub mod pb {
    tonic::include_proto!("bamboo.v1");
}

pub use service::{Caller, CypherCall, EngineService, GatewayResponse, QueryService};
