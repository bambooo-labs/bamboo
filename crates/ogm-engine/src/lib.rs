// SPDX-License-Identifier: Elastic-2.0
//! `ogm-engine`: Partition Writer, Stateless Reader, graph transactions and
//! memory procedures.
//!
//! * [`kv`]         — `KvRead` over SlateDB handles + scan budgets
//! * [`graph`]      — graph reads and `GraphTx` (atomic index maintenance)
//! * [`writer`]     — fenced single writer with `TX/` idempotency
//! * [`reader`]     — stateless `DbReader` with `min_seq` barrier
//! * [`compactor`]  — standalone compactor/GC role
//! * [`procedures`] — `memory.invalidate`
//! * [`recall`]     — `memory.recall`, `memory.keyword`, `memory.vector`
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::todo,
    clippy::unimplemented
)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod compactor;
pub mod graph;
pub mod kv;
pub mod procedures;
pub mod reader;
pub mod recall;
pub mod writer;
