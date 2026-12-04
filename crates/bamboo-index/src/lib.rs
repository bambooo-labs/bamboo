// SPDX-License-Identifier: Elastic-2.0
//! `bamboo-index`: pure, I/O-free indexers.
//!
//! * [`tokenizer`] — lowercase Unicode tokenizer with stopwords
//! * [`bm25`]      — Okapi BM25 scorer and posting-maintenance deltas
//! * [`vector`]    — 772-byte scaled `int8` vectors with SIMD dot products
//! * [`fusion`]    — Reciprocal Rank Fusion and temporal/confidence ranking
//! * [`timephrase`] — rule-based time phrases ("last month", "latest") for recall
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::todo,
    clippy::unimplemented
)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod bm25;
pub mod fusion;
pub mod ivf;
pub mod pieces;
pub mod timephrase;
pub mod tokenizer;
pub mod vector;
