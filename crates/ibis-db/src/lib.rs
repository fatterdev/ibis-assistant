//! ibis-db — SurrealDB layer for Ibis Assistant.
//!
//! Architecture:
//! - [`executor`]: the `Executor` trait (`execute` / `smart_query`) + retry policy.
//! - [`value`]: the SurrealValue codec boundary — the one place raw responses become
//!   typed values (quirks Q1–Q12 from encoded exactly once).
//! - [`ids`]: record-ID formatting/sanitization/escaping helpers.
//! - [`schema`]: final-state DDL (migrations 1–5 folded in per D16).
//! - [`migrate`]: migration framework (version record + UPSERT-only) plus the
//!   WQ-10 `min_client_version` gate.
//! - [`lease`]: WQ-10 `runtime_lease` — coarse runtime leases with epoch fencing.
//! - [`runtime`]: WQ-10 `runtime` — the peer registry (boot identity, roles,
//!   capabilities, heartbeat) of a shared topology.
//! - [`bootstrap`]: WQ-10 schema/migration owner bootstrap (lease-gated, default
//!   off; the legacy path is today's behavior).
//! - [`process`]: binary install/upgrade + embedded SurrealDB process lifecycle.
//! - [`tables`]: typed row structs per table, consumed by the search/ingest lanes.

pub mod bootstrap;
pub mod error;
pub mod executor;
pub mod ids;
pub mod lease;
pub mod migrate;
pub mod process;
pub mod runtime;
pub mod schema;
pub mod tables;
pub mod value;

pub use error::{DbError, ProcessError};
pub use executor::{Executor, QueryOutcome, SurrealDbExecutor, Vars};
