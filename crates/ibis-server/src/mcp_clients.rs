//! WQ-15 — live MCP client registry.
//!
//! One row per initialized MCP session (HTTP Streamable or stdio): client
//! name/version, protocol, transport, actor, connection time, last activity,
//! tool calls and errors. The registry is process-local and content-free; the
//! topology report reads it for the "MCP clients" panel.
//!
//! The `IbisServer` instance registers on `initialized` and unregisters on
//! drop; `tools::dispatch` records every call. A session that stops updating
//! is marked `stale` after 60 s so a leaked HTTP session cannot look alive.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

use chrono::{SecondsFormat, Utc};
use serde::Serialize;

const STALE_AFTER_SECS: i64 = 60;

/// Result of `forget_stale`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgetOutcome {
    /// No session with that id.
    Missing,
    /// The session is still live: never removed by the UI.
    Connected,
    /// The stale session was removed.
    Forgotten,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpClientInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub protocol: String,
    pub transport: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    pub connected_at: String,
    pub last_seen: String,
    pub tool_calls: u64,
    pub errors: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,
    /// `connected` | `stale`
    pub status: String,
}

#[derive(Debug, Clone)]
struct ClientState {
    info: McpClientInfo,
    last_seen_unix: i64,
}

pub struct McpClientRegistry {
    clients: Mutex<BTreeMap<String, ClientState>>,
}

static REGISTRY: OnceLock<McpClientRegistry> = OnceLock::new();

pub fn global() -> &'static McpClientRegistry {
    REGISTRY.get_or_init(|| McpClientRegistry {
        clients: Mutex::new(BTreeMap::new()),
    })
}

fn now() -> (String, i64) {
    let now = Utc::now();
    (
        now.to_rfc3339_opts(SecondsFormat::Millis, true),
        now.timestamp(),
    )
}

impl McpClientRegistry {
    /// Registers an initialized session. A re-register of the same id updates
    /// the metadata and keeps the counters.
    pub fn register(&self, id: &str, name: &str, version: &str, protocol: &str, transport: &str) {
        let (timestamp, unix) = now();
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let entry = clients
            .entry(id.to_string())
            .or_insert_with(|| ClientState {
                info: McpClientInfo {
                    id: id.to_string(),
                    name: name.to_string(),
                    version: version.to_string(),
                    protocol: protocol.to_string(),
                    transport: transport.to_string(),
                    actor: None,
                    connected_at: timestamp.clone(),
                    last_seen: timestamp.clone(),
                    tool_calls: 0,
                    errors: 0,
                    last_tool: None,
                    status: "connected".to_string(),
                },
                last_seen_unix: unix,
            });
        if !name.is_empty() && (entry.info.name.is_empty() || entry.info.name == "rmcp") {
            entry.info.name = name.to_string();
        }
        if !version.is_empty() {
            entry.info.version = version.to_string();
        }
        if !protocol.is_empty() {
            entry.info.protocol = protocol.to_string();
        }
        if !transport.is_empty() {
            entry.info.transport = transport.to_string();
        }
        entry.info.last_seen = timestamp;
        entry.last_seen_unix = unix;
    }

    /// Records one tool call. `client_hint` is the HTTP `User-Agent` when
    /// available; it replaces the generic `rmcp` library name.
    pub fn record(
        &self,
        id: &str,
        actor: Option<&str>,
        tool: &str,
        is_error: bool,
        client_hint: Option<&str>,
    ) {
        let (timestamp, unix) = now();
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(entry) = clients.get_mut(id) else {
            return;
        };
        entry.info.last_seen = timestamp;
        entry.last_seen_unix = unix;
        entry.info.tool_calls += 1;
        if is_error {
            entry.info.errors += 1;
        }
        entry.info.last_tool = Some(tool.to_string());
        if let Some(actor) = actor.map(str::trim).filter(|value| !value.is_empty()) {
            entry.info.actor = Some(actor.to_string());
        }
        if let Some(hint) = client_hint.map(str::trim).filter(|value| !value.is_empty()) {
            if entry.info.name.is_empty() || entry.info.name == "rmcp" {
                entry.info.name = hint.to_string();
            }
        }
    }

    /// Removes a session (server drop).
    pub fn disconnect(&self, id: &str) {
        self.clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(id);
    }

    /// Session id + client label for an initialized session. Used by the tool
    /// dispatcher to stamp `client_id`/`client_name` on activity events.
    pub fn identity(&self, id: &str) -> Option<(String, String)> {
        let clients = self
            .clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        clients
            .get(id)
            .map(|state| (state.info.id.clone(), state.info.name.clone()))
    }

    /// Removes a *stale* session. A connected session is never forgotten from
    /// here: the UI must not be able to hide a live client.
    pub fn forget_stale(&self, id: &str) -> ForgetOutcome {
        let now = Utc::now().timestamp();
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let stale = clients
            .get(id)
            .map(|state| now - state.last_seen_unix > STALE_AFTER_SECS);
        match stale {
            None => ForgetOutcome::Missing,
            Some(false) => ForgetOutcome::Connected,
            Some(true) => {
                clients.remove(id);
                ForgetOutcome::Forgotten
            }
        }
    }

    /// Snapshot sorted by most recent activity.
    pub fn snapshot(&self) -> Vec<McpClientInfo> {
        let now = Utc::now().timestamp();
        let clients = self
            .clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut rows: Vec<McpClientInfo> = clients
            .values()
            .map(|state| {
                let mut info = state.info.clone();
                info.status = if now - state.last_seen_unix > STALE_AFTER_SECS {
                    "stale".to_string()
                } else {
                    "connected".to_string()
                };
                info
            })
            .collect();
        rows.sort_by(|a, b| b.last_seen.cmp(&a.last_seen));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_record_and_snapshot() {
        let registry = McpClientRegistry {
            clients: Mutex::new(BTreeMap::new()),
        };
        registry.register("c1", "rmcp", "3.7.0", "2026-07-28", "http");
        registry.record(
            "c1",
            Some("fabio1"),
            "memory_list",
            false,
            Some("vscode/1.151"),
        );
        registry.record("c1", None, "memory_add", true, None);
        let rows = registry.snapshot();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.name, "vscode/1.151");
        assert_eq!(row.actor.as_deref(), Some("fabio1"));
        assert_eq!(row.tool_calls, 2);
        assert_eq!(row.errors, 1);
        assert_eq!(row.last_tool.as_deref(), Some("memory_add"));
        assert_eq!(row.status, "connected");
        registry.disconnect("c1");
        assert!(registry.snapshot().is_empty());
    }

    #[test]
    fn identity_and_forget_only_stale_sessions() {
        let registry = McpClientRegistry {
            clients: Mutex::new(BTreeMap::new()),
        };
        assert_eq!(registry.forget_stale("missing"), ForgetOutcome::Missing);
        assert_eq!(registry.identity("missing"), None);

        registry.register("live", "VS Code", "1.0", "2026-07-28", "http");
        registry.register("dead", "Cursor", "0.9", "2026-07-28", "http");
        assert_eq!(
            registry.identity("live"),
            Some(("live".to_string(), "VS Code".to_string()))
        );
        assert_eq!(registry.forget_stale("live"), ForgetOutcome::Connected);
        assert_eq!(registry.snapshot().len(), 2, "a live session is kept");

        {
            let mut clients = registry.clients.lock().unwrap();
            let dead = clients.get_mut("dead").expect("dead session");
            dead.last_seen_unix -= STALE_AFTER_SECS + 5;
        }
        assert_eq!(registry.forget_stale("dead"), ForgetOutcome::Forgotten);
        let rows = registry.snapshot();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "live");
    }
}
