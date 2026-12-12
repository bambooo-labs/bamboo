// SPDX-License-Identifier: Elastic-2.0
//! `bamboo-engine`: Partition Writer, Stateless Reader, graph transactions and
//! memory procedures.
//!
//! * [`engine`]     — parse → plan → route → execute facade
//! * [`executor`]   — Cypher operators and expression evaluation
//! * [`value`]      — runtime values
//! * [`kv`]         — `KvRead` over SlateDB handles + scan budgets
//! * [`graph`]      — graph reads and `GraphTx` (atomic index maintenance)
//! * [`writer`]     — fenced single writer with `TX/` idempotency
//! * [`reader`]     — stateless `DbReader` with `min_seq` barrier
//! * [`compactor`]  — standalone compactor/GC role
//! * [`procedures`] — `memory.invalidate`
//! * [`recall`]     — `memory.recall`, `memory.keyword`, `memory.vector`
//! * [`share`]      — sharing with named people, restricted memories
//! * [`whoknows`]   — `org.whoKnows`
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::todo,
    clippy::unimplemented
)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod audit;
pub mod compactor;
pub mod confirm;
pub mod consolidate;
pub mod embed;
pub mod engine;
pub mod executor;
pub mod graph;
pub mod ivf;
pub mod kv;
pub mod org;
pub mod procedures;
pub mod reader;
pub mod recall;
pub mod reembed;
pub mod share;
pub mod suggest;
pub mod value;
pub mod whoknows;
pub mod writer;

pub use engine::{classify, Engine, QueryRequest, QueryResponse};
