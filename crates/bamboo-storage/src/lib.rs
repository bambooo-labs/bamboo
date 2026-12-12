// SPDX-License-Identifier: Elastic-2.0
//! `bamboo-storage`: object store construction, foyer caching, SlateDB handles,
//! writer leases and the storage conformance suite.
//!
//! * [`backend`]     — `file://`, `s3://`, `memory://` object stores
//! * [`audit_inbox`] — security events waiting for the audit trail
//! * [`cache`]       — foyer L1 RAM / L2 NVMe `DbCache`
//! * [`db`]          — SlateDB writer, reader, compactor, GC wrappers
//! * [`tokens`]      — issued access tokens in `_catalog/tokens/`
//! * [`users`]       — people (password hashes, roles) and console sessions
//! * [`oauth`]       — OAuth clients and one-time codes in `_catalog/oauth/`
//! * [`lease`]       — `_catalog/leases/<partition>.json` epoch fencing
//! * [`conformance`] — 8-check backend conformance runner
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::todo,
    clippy::unimplemented
)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod audit_inbox;
pub mod backend;
pub mod cache;
pub mod conformance;
pub mod db;
pub mod lease;
pub mod oauth;
pub mod tokens;
pub mod users;

pub use slatedb;
pub use slatedb::object_store;
