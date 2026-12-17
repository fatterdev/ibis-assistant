//! WQ-12 F2 — the plugin child's loopback MCP bridge.
//!
//! A plugin runtime is launched by the IDE as a **stdio** MCP child. The
//! `ibis memory session` recall hook and `ibis hook` capture hook are separate
//! processes, so they cannot talk to the child over stdio. This module gives
//! the child a second, loopback-only Streamable HTTP MCP listener and
//! publishes its endpoint + per-process bearer token in the plugin data
//! directory (`mcp-bridge-<pid>.json`). The CLI discovers the file, probes the
//! endpoint, and falls back to it when no daemon answers.
//!
//! Security / lifecycle:
//! - bind `127.0.0.1:0` only, never a wildcard address;
//! - every route requires `Authorization: Bearer <token>`; the token is 32
//!   hex chars from a CSPRNG and the file is chmod 0600 on Unix (the plugin
//!   data directory is already user-scoped on Windows);
//! - the file is written atomically and removed on graceful shutdown; a stale
//!   file is harmless because the CLI probes the endpoint before use;
//! - `IBIS_PLUGIN_BRIDGE=0` opts out (the stdio surface keeps working).
//!
//! The bridge reuses the same `AppState` and `IbisServer` factory as the HTTP
//! daemon, so the tool surface is identical; it never starts the consolidation
//! loop (that remains daemon-owned).

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use ibis_core::config::{McpBridgeEndpoint, MCP_BRIDGE_VERSION};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::tower::StreamableHttpService;
use tokio_util::sync::CancellationToken;

use crate::mcp_server::IbisServer;
use crate::state::AppState;

/// A live bridge. Dropping it does not stop the task; call [`Self::stop`].
pub struct PluginBridge {
    endpoint: McpBridgeEndpoint,
    path: String,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl PluginBridge {
    /// The discovery record (including the bearer token — never log it).
    pub fn endpoint(&self) -> &McpBridgeEndpoint {
        &self.endpoint
    }

    /// Path of the discovery file.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Stops the listener, waits for the graceful drain, and removes the
    /// discovery file when it still belongs to this process.
    pub async fn stop(self) {
        self.shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(8), self.task).await;
        // Only remove our own record: a newer process with a recycled pid may
        // have replaced it after a crash.
        if let Ok(raw) = std::fs::read_to_string(&self.path) {
            if let Ok(current) = serde_json::from_str::<McpBridgeEndpoint>(&raw) {
                if current.token == self.endpoint.token {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
    }
}

/// Starts the bridge for a plugin runtime, using the configured plugin data
/// directory. Returns `Ok(None)` when the runtime is not a plugin or the
/// bridge is explicitly disabled; a real startup failure is `Err`.
pub async fn start(
    state: Arc<AppState>,
    with_logging: bool,
) -> Result<Option<PluginBridge>, String> {
    if !state.config().is_plugin() {
        return Ok(None);
    }
    if bridge_disabled() {
        return Ok(None);
    }
    let dir = ibis_core::config::data_dir("plugin");
    start_in(&dir, state, with_logging).await.map(Some)
}

fn bridge_disabled() -> bool {
    matches!(
        std::env::var("IBIS_PLUGIN_BRIDGE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "off" | "no"
    )
}

/// Testable seam: starts the bridge and writes the discovery file under
/// `dir` instead of the process plugin data directory.
pub async fn start_in(
    dir: &str,
    state: Arc<AppState>,
    with_logging: bool,
) -> Result<PluginBridge, String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("create plugin data directory {dir}: {error}"))?;
    cleanup_stale_bridges(dir);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| format!("bind plugin MCP bridge: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("plugin MCP bridge address: {error}"))?
        .port();

    let cfg = state.config();
    let workspace = cfg.workspace.clone();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let endpoint = McpBridgeEndpoint {
        version: MCP_BRIDGE_VERSION,
        url: format!("http://127.0.0.1:{port}/mcp"),
        token: token.clone(),
        pid: std::process::id(),
        workspace,
        started_at: chrono::Utc::now().to_rfc3339(),
    };

    let mcp_service: StreamableHttpService<IbisServer, LocalSessionManager> =
        StreamableHttpService::new(
            {
                let state = state.clone();
                move || Ok(IbisServer::new(state.clone(), with_logging))
            },
            Arc::new(LocalSessionManager::default()),
            ibis_httpserver::streamable_http_config(),
        );
    let app = ibis_httpserver::mux::handler(
        cfg,
        mcp_service,
        crate::registry::discovery_tools(),
        None,
        None,
        None,
    );
    let app = app.layer(middleware::from_fn_with_state(
        Arc::<str>::from(token),
        require_bearer,
    ));

    let path = ibis_core::config::mcp_bridge_path(dir, endpoint.pid);
    let tmp = format!("{path}.tmp");
    let body = serde_json::to_vec_pretty(&endpoint)
        .map_err(|error| format!("serialize plugin MCP endpoint: {error}"))?;
    std::fs::write(&tmp, body).map_err(|error| format!("write {tmp}: {error}"))?;
    restrict_permissions(&tmp)?;
    // A crashed previous process may have left a file for this pid; replace it
    // atomically (Windows rename does not overwrite).
    let _ = std::fs::remove_file(&path);
    std::fs::rename(&tmp, &path).map_err(|error| format!("publish {path}: {error}"))?;

    let shutdown = CancellationToken::new();
    let task = {
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            if let Err(error) = ibis_httpserver::mux::serve(listener, app, shutdown).await {
                tracing::warn!("plugin MCP bridge stopped: {error}");
            }
        })
    };

    tracing::info!(
        "plugin MCP bridge listening on {} (pid {}, discovery {path})",
        endpoint.url,
        endpoint.pid
    );
    Ok(PluginBridge {
        endpoint,
        path,
        shutdown,
        task,
    })
}

/// Best-effort age-based cleanup: a killed child cannot remove its discovery
/// file. A stale file is already harmless (the CLI probes the endpoint), but
/// this keeps the plugin data directory bounded. Files whose timestamp cannot
/// be parsed are left alone.
fn cleanup_stale_bridges(dir: &str) {
    const STALE_AGE_SECS: i64 = 7 * 24 * 60 * 60;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = chrono::Utc::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(ibis_core::config::MCP_BRIDGE_FILE_PREFIX) || !name.ends_with(".json")
        {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(endpoint) = serde_json::from_str::<McpBridgeEndpoint>(&raw) else {
            continue;
        };
        let Ok(started) = chrono::DateTime::parse_from_rfc3339(&endpoint.started_at) else {
            continue;
        };
        if now.signed_duration_since(started).num_seconds() > STALE_AGE_SECS {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(unix)]
fn restrict_permissions(path: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("chmod {path}: {error}"))
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &str) -> Result<(), String> {
    // The plugin data directory is per-user (%LOCALAPPDATA%\ibis\plugin); the
    // file inherits that ACL. The token is still required over the socket.
    Ok(())
}

/// Rejects every request without the bridge bearer token. Applied as the
/// outermost layer, so even discovery and MCP initialize are protected.
async fn require_bearer(
    State(expected): State<Arc<str>>,
    request: Request,
    next: Next,
) -> Response {
    let provided = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or_default();
    if constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        next.run(request).await
    } else {
        (StatusCode::UNAUTHORIZED, "unauthorized").into_response()
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_comparison_is_length_and_content_safe() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"", b"a"));
    }

    #[test]
    fn stale_bridge_files_are_pruned_by_age() {
        let dir = tempfile::tempdir().unwrap();
        let old = McpBridgeEndpoint {
            version: MCP_BRIDGE_VERSION,
            url: "http://127.0.0.1:41000/mcp".into(),
            token: "old".into(),
            pid: 1,
            workspace: String::new(),
            started_at: (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339(),
        };
        let fresh = McpBridgeEndpoint {
            started_at: chrono::Utc::now().to_rfc3339(),
            pid: 2,
            ..old.clone()
        };
        std::fs::write(
            dir.path().join("mcp-bridge-1.json"),
            serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("mcp-bridge-2.json"),
            serde_json::to_vec(&fresh).unwrap(),
        )
        .unwrap();

        cleanup_stale_bridges(dir.path().to_str().unwrap());
        assert!(!dir.path().join("mcp-bridge-1.json").exists());
        assert!(dir.path().join("mcp-bridge-2.json").exists());
    }
}
