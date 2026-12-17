//! WQ-10 T2.4 — runtime topology observability.
//!
//! Three surfaces share one payload ([`RuntimeStatus`]):
//!
//! - `GET /api/v1/runtime/status` (read-only; mounted by the HTTP mux);
//! - `ibis runtime status` (same JSON on stdout, one summary line on stderr);
//! - the Settings UI "Runtime" panel (read-only).
//!
//! The payload is `{self, role, leases:[{duty,owner,epoch,expires_at}], peers}`
//! from the spec, plus additive fields (`heartbeat_at`, `held_by_self`,
//! `is_self`, `warnings`, `generated_at`) that make the view actionable. All
//! times come from the database (`time::now()`), never from the local clock.
//!
//! `leases`/`peers` are empty when `runtime.leases.enabled=false` (the legacy
//! per-process topology): the local `self` block still shows the resolved role
//! and duties, so the endpoint is useful on the embedded default too.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use ibis_core::config::Config;
use ibis_db::value::Datetime;

use crate::topology::TopologyRuntime;

/// One `runtime status` payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeStatus {
    /// Server-side generation time (RFC3339, UTC).
    pub generated_at: String,
    /// Resolved role of this process (`all`, `mcp`, `ingest`, `worker`, `auto`).
    pub role: String,
    /// This process.
    #[serde(rename = "self")]
    pub this: SelfStatus,
    /// Every lease row in the store, ordered by duty.
    pub leases: Vec<LeaseStatus>,
    /// Every registered peer, newest `last_seen` first.
    pub peers: Vec<PeerStatus>,
    /// Non-fatal read failures (DB absent/unreachable) — the view degrades, it
    /// never fails the request.
    pub warnings: Vec<String>,
}

/// The local process block (`self` in JSON).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelfStatus {
    /// `runtime:⟨…⟩` peer id, when leases are enabled and registration worked.
    pub peer_id: Option<String>,
    /// `host:pid:uuid8` owner shared with the leases.
    pub owner: String,
    pub host: String,
    pub pid: i64,
    pub version: String,
    pub role: String,
    /// Duties this process would run (role/auto gating applied).
    pub duties: Vec<String>,
    pub capabilities: Vec<String>,
    pub leases_enabled: bool,
    pub schema_owner: bool,
    pub lease_secs: u64,
    pub heartbeat_secs: u64,
    /// Peer row `started_at`, when the peer is registered.
    pub started_at: Option<Datetime>,
}

/// One `runtime_lease` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaseStatus {
    pub duty: String,
    pub owner: String,
    pub epoch: i64,
    pub expires_at: Option<Datetime>,
    pub heartbeat_at: Option<Datetime>,
    /// `owner == self.owner`: this process holds the duty.
    pub held_by_self: bool,
}

/// One `runtime` peer row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerStatus {
    pub id: String,
    pub host: String,
    pub pid: i64,
    pub version: String,
    pub roles: Vec<String>,
    pub capabilities: Vec<String>,
    pub started_at: Option<Datetime>,
    pub last_seen: Option<Datetime>,
    /// The row belongs to this process.
    pub is_self: bool,
}

impl RuntimeStatus {
    /// One-line summary for the CLI stderr and the boot/status logs.
    pub fn summary(&self) -> String {
        format!(
            "role={} leases={} peers={} owner={}",
            self.role,
            self.leases.len(),
            self.peers.len(),
            self.this.owner
        )
    }
}

/// The read-only HTTP router: `GET /api/v1/runtime/status`.
///
/// Mounted by [`ibis_httpserver::mux::handler_with_runtime`] at the absolute
/// path (the settings API merge is not used, so the settings router stays
/// focused).
pub fn router(topology: Arc<TopologyRuntime>) -> Router {
    Router::new()
        .route("/api/v1/runtime/status", get(status_handler))
        .with_state(topology)
}

async fn status_handler(State(topology): State<Arc<TopologyRuntime>>) -> Response {
    Json(topology.status().await).into_response()
}

/// `ibis runtime status [--url <base|endpoint>] [--json]`.
///
/// Defaults to the configured daemon (`bind_address:port`), so the common case
/// needs no flags. Prints the same JSON payload on stdout; a one-line summary
/// goes to stderr. Exit codes: 0 success, 2 usage/HTTP/parse failure.
pub fn run_runtime_cli(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        usage();
        return 2;
    };
    if sub != "status" {
        usage();
        return 2;
    }
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => index += 1,
            "--url" => {
                if index + 1 >= args.len() {
                    eprintln!("runtime status: --url needs a value");
                    usage();
                    return 2;
                }
                index += 2;
            }
            other if other.starts_with("--url=") => index += 1,
            other => {
                eprintln!("runtime status: unknown argument {other:?}");
                usage();
                return 2;
            }
        }
    }
    let cfg = Config::load();
    let target = match flag_value(args, "--url") {
        Some(url) => endpoint_url(&url),
        None => endpoint_url(&default_base_url(&cfg)),
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("runtime status: cannot start the async runtime: {err}");
            return 2;
        }
    };
    match runtime.block_on(fetch_status(&target)) {
        Ok(status) => {
            match serde_json::to_string_pretty(&status) {
                Ok(json) => println!("{json}"),
                Err(err) => {
                    eprintln!("runtime status: cannot render the payload: {err}");
                    return 2;
                }
            }
            eprintln!("runtime status: {}", status.summary());
            0
        }
        Err(err) => {
            eprintln!("runtime status: {err}");
            2
        }
    }
}

fn usage() {
    eprintln!("Usage: ibis runtime status [--url <http://host:port>] [--json]");
}

fn flag_value(args: &[String], name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    for (index, arg) in args.iter().enumerate() {
        if arg == name {
            return args.get(index + 1).cloned();
        }
        if let Some(value) = arg.strip_prefix(&prefix) {
            return Some(value.to_string());
        }
    }
    None
}

fn default_base_url(cfg: &Config) -> String {
    let mut host = cfg.bind_address.trim().to_string();
    if host.is_empty() || host == "0.0.0.0" {
        host = "127.0.0.1".to_string();
    } else if host == "::" {
        host = "[::1]".to_string();
    } else if host.contains(':') && !host.starts_with('[') {
        host = format!("[{host}]");
    }
    format!("http://{host}:{}", cfg.port)
}

fn endpoint_url(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if base.ends_with("/api/v1/runtime/status") {
        base.to_string()
    } else {
        format!("{base}/api/v1/runtime/status")
    }
}

async fn fetch_status(url: &str) -> Result<RuntimeStatus, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|err| format!("cannot build the HTTP client: {err}"))?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|err| format!("GET {url} failed: {err}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|err| format!("GET {url}: cannot read the body: {err}"))?;
    if !status.is_success() {
        return Err(format!("GET {url} returned HTTP {status}: {body}"));
    }
    serde_json::from_str(&body)
        .map_err(|err| format!("GET {url} returned an invalid status payload: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_url_accepts_base_or_full_path() {
        assert_eq!(
            endpoint_url("http://127.0.0.1:3031"),
            "http://127.0.0.1:3031/api/v1/runtime/status"
        );
        assert_eq!(
            endpoint_url("http://127.0.0.1:3031/"),
            "http://127.0.0.1:3031/api/v1/runtime/status"
        );
        assert_eq!(
            endpoint_url("http://127.0.0.1:3031/api/v1/runtime/status"),
            "http://127.0.0.1:3031/api/v1/runtime/status"
        );
    }

    #[test]
    fn default_base_url_maps_wildcards_to_loopback() {
        let cfg = Config {
            bind_address: "0.0.0.0".into(),
            port: 3031,
            ..Config::default()
        };
        assert_eq!(default_base_url(&cfg), "http://127.0.0.1:3031");

        let cfg = Config {
            bind_address: "::".into(),
            port: 3031,
            ..Config::default()
        };
        assert_eq!(default_base_url(&cfg), "http://[::1]:3031");

        let cfg = Config {
            bind_address: "127.0.0.1".into(),
            port: 3031,
            ..Config::default()
        };
        assert_eq!(default_base_url(&cfg), "http://127.0.0.1:3031");
    }

    #[test]
    fn status_serializes_self_as_a_json_key() {
        let status = RuntimeStatus {
            generated_at: "2026-11-27T00:00:00Z".into(),
            role: "all".into(),
            this: SelfStatus {
                peer_id: None,
                owner: "host:1:abcd".into(),
                host: "host".into(),
                pid: 1,
                version: "0.2.0".into(),
                role: "all".into(),
                duties: vec!["consolidation".into()],
                capabilities: vec![],
                leases_enabled: false,
                schema_owner: true,
                lease_secs: 60,
                heartbeat_secs: 20,
                started_at: None,
            },
            leases: vec![],
            peers: vec![],
            warnings: vec![],
        };
        let json = serde_json::to_value(&status).expect("json");
        assert_eq!(json["self"]["owner"], "host:1:abcd");
        assert_eq!(json["role"], "all");
        assert!(json.get("leases").is_some());
        assert!(json.get("peers").is_some());
        assert_eq!(
            status.summary(),
            "role=all leases=0 peers=0 owner=host:1:abcd"
        );
    }

    #[tokio::test]
    async fn status_with_leases_off_is_local_and_empty() {
        let cfg = Config::default();
        let topology =
            TopologyRuntime::start(&cfg, None, tokio_util::sync::CancellationToken::new()).await;
        let status = topology.status().await;
        assert_eq!(status.this.role, status.role);
        assert!(!status.this.leases_enabled);
        assert!(status.leases.is_empty());
        assert!(status.peers.is_empty());
        assert!(status.warnings.is_empty());
    }

    #[tokio::test]
    async fn status_with_leases_on_and_no_db_degrades_honestly() {
        let cfg = Config {
            runtime: ibis_core::config::RuntimeConfig {
                leases: ibis_core::config::RuntimeLeaseConfig {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Config::default()
        };
        let topology =
            TopologyRuntime::start(&cfg, None, tokio_util::sync::CancellationToken::new()).await;
        let status = topology.status().await;
        assert!(status.this.leases_enabled);
        assert!(status.leases.is_empty());
        assert!(status.peers.is_empty());
        assert!(
            status
                .warnings
                .iter()
                .any(|warning| warning.contains("database is not connected")),
            "{:?}",
            status.warnings
        );
    }
}
