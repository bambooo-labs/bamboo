// SPDX-License-Identifier: Elastic-2.0
//! `bamboo-core`: zero-I/O foundation types for Graph Memory.
//!
//! * [`id`]     — `UUIDv7` [`ObjectId`] and [`IdempotencyKey`]
//! * [`model`]  — persisted records, visibility scopes, fixed-width codecs
//! * [`keys`]   — the 13-prefix SlateDB key layout
//! * [`config`] — TOML configuration
//! * [`error`]  — [`BambooError`] and [`Result`]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::todo,
    clippy::unimplemented
)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod config;
pub mod error;
pub mod id;
pub mod keys;
pub mod model;

pub use error::{BambooError, Result};
pub use id::{IdempotencyKey, ObjectId};
pub use keys::Key;
pub use model::{ScopeSet, TemporalFilter, Value, Visibility};
