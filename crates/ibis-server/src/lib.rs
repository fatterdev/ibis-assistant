//! ibis-server library surface — the `ibis` binary's modules,
//! exposed so the contract-gate integration tests (`tests/tool_contract_test.rs`,
//! `tests/ticket_args_test.rs`) can drive the D3 registry and the arg
//! helpers (the / were
//! `package main` unit tests; the Rust port reaches the same code through
//! the library target).
//!
//! The daemon/service lane appends its modules here (`pub mod service;` /
//! `pub mod daemon_*;`) — see the `dispatch_service_command` seam in the
//! binary.

pub mod activity;
pub mod agent_run;
pub mod approvals;
pub mod args;
pub mod assembly;
pub mod collision;
pub mod conflict;
pub mod consolidation;
pub mod eval_mode;
pub mod harness;
pub mod health;
pub mod identity;
pub mod log_ship;
pub mod log_sources;
pub mod mcp_clients;
pub mod mcp_server;
pub mod plugin_bridge;
pub mod progress;
pub mod prompts;
pub mod registry;
pub mod repo_identity;
pub mod resources;
pub mod runtime_status;
pub mod sampling;
pub mod state;
pub mod tasks;
pub mod telemetry;
pub mod tool_discovery;
pub mod tools;
pub mod tools_memory;
pub mod tools_ticket;
pub mod topology;
pub mod topology_report;
pub mod workspace_report;

// --- Lane N-service append point: PID-file daemon + Windows SCM program
// --- (D10), with the F-011 one-pass elevation for install/uninstall.
pub mod daemon;
pub mod service;
