// SPDX-License-Identifier: Elastic-2.0
//! `bamboo-cypher`: hand-written openCypher lexer, parser and planner.
//!
//! * [`lexer`]   — tokens with line/column positions
//! * [`ast`]     — Phase 1 openCypher AST
//! * [`parser`]  — recursive-descent parser (read/write clauses, `CALL ... YIELD`, admin)
//! * [`planner`] — logical plan with mandatory visibility guards and guardrails
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::todo,
    clippy::unimplemented
)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod ast;
pub mod lexer;
pub mod parser;
pub mod planner;

pub use parser::parse;
pub use planner::{plan, LogicalPlan, PlanContext};
