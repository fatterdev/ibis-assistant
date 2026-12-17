//! WQ-14 T0.2 - read-only product health probes and CLI.
//!
//! Every probe is bounded and fail-open: a failing query becomes a warning in
//! the snapshot, never a CLI error. The probe/CLI/report paths are read-only;
//! the T2.1 [`actions`] executor is the only writing path (whitelisted
//! maintenance actions, never memory content).

pub mod actions;
pub mod advice;
pub mod cli;
pub mod collector;
pub mod dynamics;
pub mod http;
pub mod notify;
pub mod probe;
pub mod report;
pub mod rollup;
pub mod rules;
pub mod surface;

pub use actions::{AutoSafeExecutor, StateIngestSink};
pub use cli::{run_doctor, run_dynamics_report, run_health_advice, run_status};

/// Content-free error text for the health logs: redacts SQL/query bodies,
/// absolute paths and URLs, collapses control characters and caps the length.
/// Use this for every `tracing` field that carries a driver/IO error.
pub fn safe_error(error: &(impl std::fmt::Display + ?Sized)) -> String {
    ibis_core::health::sanitize_text(&error.to_string(), 300)
}
