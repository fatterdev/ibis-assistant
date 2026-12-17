//! F0.4 MCP resources — memory, rules and tickets as first-class resources:
//! the URI templates `ibis://memory/{kind}/{id}`, `ibis://rules/{name}`
//! and `ibis://ticket/{id}`, the read dispatch backing
//! `resources/read`, and the live-update registry that turns memory
//! mutations into `notifications/resources/updated` on the transport's
//! notification lane.
//!
//! Two subscription mechanisms are served, keyed by the negotiated protocol
//! revision (rmcp 3.7 dispatches per client):
//! - legacy `resources/subscribe` / `resources/unsubscribe` (≤ 2025-11-25):
//!   the requesting connection's peer handle is registered per URI;
//! - `subscriptions/listen` (≥ 2026-07-28): one [`SubscriptionSink`] per
//!   accepted listen request is registered for the URIs in its accepted
//!   filter, and removed when the listen request is cancelled.
//!
//! The registry is connection-aware: a re-subscribe from the same connection
//! replaces its earlier registration for the same URI, and fires are exact
//! URI matches (the MCP subscribe model is per concrete resource URI, not
//! per template).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::future::{BoxFuture, FutureExt};
use rmcp::model::{ErrorData, ResourceTemplate, ResourceUpdatedNotificationParam};
use rmcp::service::SubscriptionSink;
use rmcp::Peer;
use rmcp::RoleServer;

use crate::state::AppState;
use ibis_db::ids::record_id_to_plain;
use ibis_search::ActorContext;

/// The memory kinds addressable via `ibis://memory/{kind}/{id}` — the
/// full typed-memory set (working_state/observation/reasoning included;
/// the F0.3 prompt completions use the narrower durable subset).
pub const MEMORY_URI_KINDS: &[&str] = &[
    "decision",
    "fix",
    "constraint",
    "rule",
    "gotcha",
    "design",
    "fact",
    "working_state",
    "observation",
    "reasoning",
];

/// URI template for one typed memory.
pub const MEMORY_TEMPLATE: &str = "ibis://memory/{kind}/{id}";
/// URI template for one current team rule (by title or record id).
pub const RULES_TEMPLATE: &str = "ibis://rules/{name}";
/// URI template for one ticket/work item.
pub const TICKET_TEMPLATE: &str = "ibis://ticket/{id}";
/// URI template for one durable task (E16).
pub const TASKS_TEMPLATE: &str = "ibis://tasks/{id}";
/// Collection URI for active tasks (E16).
pub const TASKS_URI: &str = "ibis://tasks";
/// WQ-11 T2.4: read-only log-source review/monitor snapshot.
pub const LOG_SOURCES_URI: &str = "ibis://logs/sources";
/// WQ-11 T2.4: one log source (metadata, files, anomaly counts).
pub const LOG_SOURCE_TEMPLATE: &str = "ibis://logs/sources/{id}";
/// WQ-14 T1.4: the global product-health snapshot resource.
pub const HEALTH_URI: &str = "ibis://health";
/// WQ-14 T1.4: one project health snapshot resource.
pub const HEALTH_PROJECT_TEMPLATE: &str = "ibis://health/{project}";
/// WQ-15: the live activity ring (content-free; newest last).
pub const ACTIVITY_URI: &str = "ibis://activity";

/// Builds the resource URI for a memory (`ibis://memory/{kind}/{id}`).
pub fn memory_uri(kind: &str, id: &str) -> String {
    format!("ibis://memory/{kind}/{id}")
}

/// Builds the resource URI for a rule (`ibis://rules/{name}`).
pub fn rule_uri(name: &str) -> String {
    format!("ibis://rules/{name}")
}

/// Builds the resource URI for a ticket (`ibis://ticket/{id}`).
pub fn ticket_uri(id: &str) -> String {
    format!("ibis://ticket/{id}")
}

/// One parsed `ibis://…` resource URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceUri {
    /// `ibis://memory/{kind}/{id}`
    Memory { kind: String, id: String },
    /// `ibis://rules/{name}`
    Rule { name: String },
    /// `ibis://ticket/{id}`
    Ticket { id: String },
    /// `ibis://tasks` (active tasks)
    Tasks,
    /// `ibis://tasks/{id}`
    Task { id: String },
    /// `ibis://logs/sources` (read-only review/monitor snapshot)
    LogSources,
    /// `ibis://logs/sources/{id}` (one source: metadata + files)
    LogSource { id: String },
    /// `ibis://health` (global snapshot + global advice)
    Health,
    /// `ibis://health/{project}` (project snapshot + project advice)
    HealthProject { project: String },
    /// `ibis://activity` (content-free live activity ring)
    Activity,
}

/// Parses a concrete resource URI against the four templates; `None` when
/// the URI is not one of them (the guide resource and foreign schemes stay
/// with `resources/read`'s static arm).
pub fn parse_uri(uri: &str) -> Option<ResourceUri> {
    let (scheme, rest) = uri.split_once("://")?;
    if scheme != "ibis" {
        return None;
    }
    if let Some(rest) = rest.strip_prefix("memory/") {
        let (kind, id) = rest.split_once('/')?;
        let kind = kind.trim().to_ascii_lowercase();
        let id = id.trim();
        if id.is_empty() || !MEMORY_URI_KINDS.contains(&kind.as_str()) || id.contains('/') {
            return None;
        }
        return Some(ResourceUri::Memory {
            kind,
            id: id.to_string(),
        });
    }
    if let Some(name) = rest.strip_prefix("rules/") {
        let name = name.trim();
        if name.is_empty() || name.contains('/') {
            return None;
        }
        return Some(ResourceUri::Rule {
            name: name.to_string(),
        });
    }
    if let Some(id) = rest.strip_prefix("ticket/") {
        let id = id.trim();
        if id.is_empty() || id.contains('/') {
            return None;
        }
        return Some(ResourceUri::Ticket { id: id.to_string() });
    }
    if rest == "tasks" {
        return Some(ResourceUri::Tasks);
    }
    if rest == "health" {
        return Some(ResourceUri::Health);
    }
    if rest == "activity" {
        return Some(ResourceUri::Activity);
    }
    if let Some(project) = rest.strip_prefix("health/") {
        let project = project.trim();
        if project.is_empty() || project.contains('/') {
            return None;
        }
        return Some(ResourceUri::HealthProject {
            project: project.to_string(),
        });
    }
    if rest == "logs/sources" {
        return Some(ResourceUri::LogSources);
    }
    if let Some(id) = rest.strip_prefix("logs/sources/") {
        let id = id.trim();
        if id.is_empty() || id.contains('/') {
            return None;
        }
        return Some(ResourceUri::LogSource { id: id.to_string() });
    }
    if let Some(id) = rest.strip_prefix("tasks/") {
        let id = id.trim();
        if id.is_empty() || id.contains('/') {
            return None;
        }
        let id = ibis_optimization::tasks::task_record_id(id).ok()?;
        return Some(ResourceUri::Task { id });
    }
    None
}

/// The `resources/templates/list` table (F0.4): one row per template, JSON
/// mime (rows are machine-shaped projections of the same data the tools
/// return).
pub fn resource_templates() -> Vec<ResourceTemplate> {
    vec![
        ResourceTemplate::new(MEMORY_TEMPLATE, "Typed Memory")
            .with_title("Typed Memory")
            .with_description(
                "One typed memory with provenance and supersession lineage (the memory_expand \
                 projection); {kind} is one of decision|fix|constraint|rule|gotcha|design|fact|\
                 working_state|observation|reasoning.",
            )
            .with_mime_type("application/json"),
        ResourceTemplate::new(RULES_TEMPLATE, "Team Rule")
            .with_title("Team Rule")
            .with_description(
                "One current team rule/convention by title (case-insensitive) or memory record id.",
            )
            .with_mime_type("application/json"),
        ResourceTemplate::new(TICKET_TEMPLATE, "Ticket")
            .with_title("Ticket / Work Item")
            .with_description(
                "One ticket or work item from the configured ticketing provider, by ID or \
                 external key.",
            )
            .with_mime_type("application/json"),
        ResourceTemplate::new(TASKS_TEMPLATE, "Durable Task")
            .with_title("Durable Task")
            .with_description(
                "One durable task envelope (E16): status, lease, checkpoint, claims and \
                 recoveries, by task record id. Cancel a running task with `tasks/cancel`; the \
                 resource then reports the cancellation.",
            )
            .with_mime_type("application/json"),
        ResourceTemplate::new(LOG_SOURCE_TEMPLATE, "Log Source")
            .with_title("Log Source")
            .with_description(
                "One WQ-11 log source: identity (project_key/source_id/version_ref), derived \
                 review state, version provenance and confidence, warnings, files and anomaly \
                 counts. Metadata only — no log content. Read-only; review actions live in the \
                 Settings Logs tab and `ibis logs sources`.",
            )
            .with_mime_type("application/json"),
        ResourceTemplate::new(HEALTH_PROJECT_TEMPLATE, "Project Health")
            .with_title("Project Health")
            .with_description(
                "Latest persisted product-health snapshot for one project: memory, usage, \
                 efficacy, storage, git, AI and runtime metrics (closed names, counts and \
                 enum labels only), open advice and warnings. Read-only; no probes run on \
                 this path. Subscribe for updates on new warn/error advice or a status change.",
            )
            .with_mime_type("application/json"),
    ]
}

/// Read outcome: the serialized body plus its mime type.
pub struct ReadBody {
    pub content: String,
    pub mime_type: &'static str,
}

fn not_found(message: String) -> ErrorData {
    ErrorData::resource_not_found(message, None)
}

/// `resources/read` for a parsed template URI (degraded mode without a DB
/// surfaces the memory lane's "database not connected" error).
pub async fn read_parsed(
    state: &Arc<AppState>,
    actor: &ActorContext,
    ticket_auth: &ibis_ticketing::AuthContext,
    uri: &ResourceUri,
) -> Result<ReadBody, ErrorData> {
    match uri {
        ResourceUri::Memory { kind, id } => read_memory(state, actor, kind, id).await,
        ResourceUri::Rule { name } => read_rule(state, name).await,
        ResourceUri::Ticket { id } => read_ticket(state, ticket_auth, id).await,
        ResourceUri::Tasks => read_tasks(state).await,
        ResourceUri::Task { id } => read_task(state, id).await,
        ResourceUri::LogSources => read_log_sources(state).await,
        ResourceUri::LogSource { id } => read_log_source(state, id).await,
        ResourceUri::Health => read_health(state, None).await,
        ResourceUri::HealthProject { project } => read_health(state, Some(project)).await,
        ResourceUri::Activity => read_activity().await,
    }
}

/// WQ-15: the live activity ring, content-free. `resources/read` is a
/// point-in-time snapshot; the SSE endpoint is the push surface.
async fn read_activity() -> Result<ReadBody, ErrorData> {
    let events = crate::activity::global().list(&crate::activity::ActivityQuery::default());
    let content = serde_json::to_string_pretty(&events)
        .map_err(|error| ErrorData::internal_error(format!("serialize activity: {error}"), None))?;
    Ok(ReadBody {
        content,
        mime_type: "application/json",
    })
}

/// Resource JSON for one task: the record id is rendered in the plain
/// `task:<hex>` form (not the driver's tagged object).
pub(crate) fn task_json(row: &crate::tasks::TaskRow) -> Result<serde_json::Value, ErrorData> {
    let mut value = serde_json::to_value(row)
        .map_err(|e| ErrorData::internal_error(format!("serialize task: {e}"), None))?;
    if let Some(object) = value.as_object_mut() {
        let id = record_id_to_plain(&row.id);
        object.insert("id".to_string(), serde_json::json!(id));
        // WQ-8 S6: MCP resources are read-only; the resource advertises the
        // cancellation path explicitly so a client never has to guess.
        object.insert(
            "cancel".to_string(),
            serde_json::json!({ "method": "tasks/cancel", "task_id": id }),
        );
    }
    Ok(value)
}

/// Reads the active task collection (`queued`/`running`, oldest first).
async fn read_tasks(state: &Arc<AppState>) -> Result<ReadBody, ErrorData> {
    let Some(tasks) = state.tasks() else {
        return Err(not_found("database not connected".to_string()));
    };
    let rows = tasks
        .active()
        .await
        .map_err(|e| ErrorData::internal_error(format!("tasks: {e}"), None))?;
    let rows: Vec<serde_json::Value> = rows.iter().map(task_json).collect::<Result<Vec<_>, _>>()?;
    let content = serde_json::to_string_pretty(&rows)
        .map_err(|e| ErrorData::internal_error(format!("serialize tasks: {e}"), None))?;
    Ok(ReadBody {
        content,
        mime_type: "application/json",
    })
}

/// WQ-11 T2.4: the read-only log-source review/monitor snapshot.
async fn read_log_sources(state: &Arc<AppState>) -> Result<ReadBody, ErrorData> {
    if !state.config().log_ingestion.review.enabled {
        let content = serde_json::json!({
            "enabled": false,
            "message": "log_ingestion.review.enabled=false",
            "sources": [],
            "counts": {}
        })
        .to_string();
        return Ok(ReadBody {
            content,
            mime_type: "application/json",
        });
    }
    let list = crate::log_sources::list_sources(
        state.db().as_deref(),
        &crate::log_sources::ListQuery::default(),
    )
    .await
    .map_err(|error| ErrorData::internal_error(format!("log sources: {error}"), None))?;
    let content = serde_json::to_string_pretty(&list).map_err(|error| {
        ErrorData::internal_error(format!("serialize log sources: {error}"), None)
    })?;
    Ok(ReadBody {
        content,
        mime_type: "application/json",
    })
}

/// WQ-11 T2.4: one log source (metadata + files + anomaly counts).
async fn read_log_source(state: &Arc<AppState>, id: &str) -> Result<ReadBody, ErrorData> {
    if !state.config().log_ingestion.review.enabled {
        let content = serde_json::json!({
            "enabled": false,
            "message": "log_ingestion.review.enabled=false",
        })
        .to_string();
        return Ok(ReadBody {
            content,
            mime_type: "application/json",
        });
    }
    let detail = crate::log_sources::detail_source(state.db().as_deref(), id)
        .await
        .map_err(|error| {
            if error.contains("not found") {
                not_found(format!("log source {id:?} not found"))
            } else {
                ErrorData::internal_error(format!("log source {id}: {error}"), None)
            }
        })?;
    let content = serde_json::to_string_pretty(&detail).map_err(|error| {
        ErrorData::internal_error(format!("serialize log source: {error}"), None)
    })?;
    Ok(ReadBody {
        content,
        mime_type: "application/json",
    })
}

/// WQ-14 T1.4: the latest persisted health snapshot + advice. A missing DB,
/// missing snapshot or disabled collector is a `status=disabled` payload, not
/// a resource error (the resource stays readable for monitoring clients).
async fn read_health(state: &Arc<AppState>, project: Option<&str>) -> Result<ReadBody, ErrorData> {
    let project = project.map(|project| state.project_key(project));
    let report = crate::health::surface::build_report(
        state,
        project.as_deref(),
        crate::health::surface::StatusSection::All,
        20,
    )
    .await;
    let content = serde_json::to_string_pretty(&report).map_err(|error| {
        ErrorData::internal_error(format!("serialize health report: {error}"), None)
    })?;
    Ok(ReadBody {
        content,
        mime_type: "application/json",
    })
}

/// Reads one task row by record id.
async fn read_task(state: &Arc<AppState>, id: &str) -> Result<ReadBody, ErrorData> {
    let Some(tasks) = state.tasks() else {
        return Err(not_found("database not connected".to_string()));
    };
    match tasks
        .get(id)
        .await
        .map_err(|e| ErrorData::internal_error(format!("task {id}: {e}"), None))?
    {
        Some(row) => {
            let value = task_json(&row)?;
            let content = serde_json::to_string_pretty(&value)
                .map_err(|e| ErrorData::internal_error(format!("serialize task: {e}"), None))?;
            Ok(ReadBody {
                content,
                mime_type: "application/json",
            })
        }
        None => Err(not_found(format!("task {id:?} not found"))),
    }
}

/// Reads one memory: the full `memory_expand` projection, with the URI kind
/// segment pinned against the record's actual kind (a stale URI is 404, not
/// a silent mismatch).
async fn read_memory(
    state: &Arc<AppState>,
    actor: &ActorContext,
    kind: &str,
    id: &str,
) -> Result<ReadBody, ErrorData> {
    if !ibis_db::ids::is_safe_record_id(id) {
        return Err(not_found(format!("memory {id:?} is not a record id")));
    }
    let service = state.search();
    let expansion = service
        .memory_expand(actor, id, 1, "")
        .await
        .map_err(|e| not_found(format!("memory {id}: {e}")))?;
    if expansion.memory.kind != kind {
        return Err(not_found(format!(
            "memory {id} is kind {}, not {kind}",
            expansion.memory.kind
        )));
    }
    let content = serde_json::to_string_pretty(&expansion)
        .map_err(|e| ErrorData::internal_error(format!("serialize memory: {e}"), None))?;
    Ok(ReadBody {
        content,
        mime_type: "application/json",
    })
}

/// Reads one rule by title (case-insensitive, current rules) or memory
/// record id; returns the same shape `get_rules` rows have.
async fn read_rule(state: &Arc<AppState>, name: &str) -> Result<ReadBody, ErrorData> {
    let service = state.search();
    let memory = if ibis_db::ids::is_safe_record_id(name) {
        service
            .memory_expand(&ActorContext::LOCAL, name, 1, "")
            .await
            .map_err(|e| not_found(format!("rule {name}: {e}")))?
            .memory
    } else {
        let rules = service
            .get_rules("", "", &[], 200)
            .await
            .map_err(|e| not_found(format!("rules lookup failed: {e}")))?;
        rules
            .into_iter()
            .find(|r| r.kind == "rule" && r.title.eq_ignore_ascii_case(name))
            .ok_or_else(|| not_found(format!("no current rule named {name:?}")))?
    };
    if memory.kind != "rule" {
        return Err(not_found(format!(
            "record {name} is kind {}, not rule",
            memory.kind
        )));
    }
    let content = serde_json::to_string_pretty(&memory)
        .map_err(|e| ErrorData::internal_error(format!("serialize rule: {e}"), None))?;
    Ok(ReadBody {
        content,
        mime_type: "application/json",
    })
}

/// Reads one ticket through the configured ticketing providers.
async fn read_ticket(
    state: &Arc<AppState>,
    auth: &ibis_ticketing::AuthContext,
    id: &str,
) -> Result<ReadBody, ErrorData> {
    match state.ticket.get(auth, "", id, "").await {
        Ok(Some(issue)) => {
            let content = serde_json::to_string_pretty(&issue)
                .map_err(|e| ErrorData::internal_error(format!("serialize ticket: {e}"), None))?;
            Ok(ReadBody {
                content,
                mime_type: "application/json",
            })
        }
        Ok(None) => Err(not_found(format!("ticket {id:?} not found"))),
        Err(e) => Err(ErrorData::internal_error(format!("ticketing: {e}"), None)),
    }
}

/// One fire closure: receives the changed resource URI, sends
/// `notifications/resources/updated` on the subscriber's lane.
pub type NotifyFn = Arc<dyn Fn(String) -> BoxFuture<'static, ()> + Send + Sync>;

/// Connection identity for a peer: the address of its shared peer-info
/// allocation (one per MCP session; clones share it). Legacy
/// unsubscribe/re-subscribe remove by connection, and same-connection
/// re-subscribes replace rather than duplicate.
pub fn peer_connection_id(peer: &Peer<RoleServer>) -> u64 {
    peer.peer_info()
        .map(|info| Arc::as_ptr(&info) as *const () as usize as u64)
        .unwrap_or(0)
}

struct Subscriber {
    token: u64,
    conn: u64,
    notify: NotifyFn,
}

/// The live-update registry behind `resources/subscribe` and
/// `subscriptions/listen`: per-URI subscriber lists with connection-aware
/// replacement, plus exact-URI fires for `notifications/resources/updated`.
#[derive(Default)]
pub struct ResourceSubscriptions {
    next_token: AtomicU64,
    inner: Mutex<HashMap<String, Vec<Subscriber>>>,
}

impl ResourceSubscriptions {
    fn new_token(&self) -> u64 {
        self.next_token.fetch_add(1, Ordering::Relaxed)
    }

    /// Registers one subscriber for `uri` (replacing any earlier
    /// registration from the same connection) and returns its token.
    pub fn subscribe(&self, uri: &str, conn: u64, notify: NotifyFn) -> u64 {
        let token = self.new_token();
        let mut inner = self.inner.lock().unwrap();
        let list = inner.entry(uri.to_string()).or_default();
        list.retain(|s| s.conn != conn);
        list.push(Subscriber {
            token,
            conn,
            notify,
        });
        token
    }

    /// Removes every registration `conn` holds for `uri`
    /// (`resources/unsubscribe`).
    pub fn unsubscribe(&self, uri: &str, conn: u64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(list) = inner.get_mut(uri) {
            list.retain(|s| s.conn != conn);
            if list.is_empty() {
                inner.remove(uri);
            }
        }
    }

    /// Removes one `subscriptions/listen` registration by token (run when
    /// the listen request is cancelled or completes).
    pub fn unsubscribe_token(&self, token: u64) {
        let mut inner = self.inner.lock().unwrap();
        let mut dead_uris = Vec::new();
        for (uri, list) in inner.iter_mut() {
            list.retain(|s| s.token != token);
            if list.is_empty() {
                dead_uris.push(uri.clone());
            }
        }
        for uri in dead_uris {
            inner.remove(&uri);
        }
    }

    /// Subscriber rows across all URIs (diagnostics/protocol-gate surface).
    pub fn subscriber_count(&self) -> usize {
        self.inner.lock().unwrap().values().map(Vec::len).sum()
    }

    /// Whether `uri` currently has at least one subscriber. The health
    /// notifier uses this to stay a no-op (and not consume its 60 s budget)
    /// when nobody is listening.
    pub fn has_subscribers(&self, uri: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .get(uri)
            .map(|list| !list.is_empty())
            .unwrap_or(false)
    }

    /// Whether any registered URI starts with `prefix` and has a subscriber
    /// (the collector uses `ibis://health` to skip its advice query entirely
    /// when no health resource is being watched).
    pub fn has_subscribers_with_prefix(&self, prefix: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .iter()
            .any(|(uri, list)| uri.starts_with(prefix) && !list.is_empty())
    }

    /// Fires `notifications/resources/updated` to every subscriber of
    /// `uri`. Send failures (a closed connection that never unsubscribed)
    /// are logged and dropped; the caller's tool result is unaffected.
    pub async fn fire(&self, uri: &str) {
        let subscribers: Vec<NotifyFn> = {
            let inner = self.inner.lock().unwrap();
            inner
                .get(uri)
                .map(|list| list.iter().map(|s| s.notify.clone()).collect())
                .unwrap_or_default()
        };
        if subscribers.is_empty() {
            return;
        }
        let uri = uri.to_string();
        let fires: Vec<BoxFuture<'static, ()>> = subscribers
            .into_iter()
            .map(|notify| notify(uri.clone()))
            .collect();
        let _ = futures::future::join_all(fires).await;
    }
}

/// Notification closure for a legacy `resources/subscribe` peer.
pub fn peer_notify(peer: Peer<RoleServer>) -> NotifyFn {
    Arc::new(move |uri: String| {
        let peer = peer.clone();
        async move {
            if let Err(e) = peer
                .notify_resource_updated(ResourceUpdatedNotificationParam::new(uri))
                .await
            {
                tracing::debug!("resources/updated delivery failed: {e}");
            }
        }
        .boxed()
    })
}

/// Notification closure for a `subscriptions/listen` sink (the sink
/// enforces the accepted URI filter itself).
pub fn sink_notify(sink: SubscriptionSink) -> NotifyFn {
    Arc::new(move |uri: String| {
        let sink = sink.clone();
        async move {
            if let Err(e) = sink.notify_resource_updated(uri).await {
                tracing::debug!("resources/updated delivery failed: {e}");
            }
        }
        .boxed()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_build_and_parse_round_trip() {
        let memory = memory_uri("decision", "memory:abc123");
        assert_eq!(
            parse_uri(&memory),
            Some(ResourceUri::Memory {
                kind: "decision".into(),
                id: "memory:abc123".into()
            })
        );
        let rule = rule_uri("No Deps On Node Builtins");
        assert_eq!(
            parse_uri(&rule),
            Some(ResourceUri::Rule {
                name: "No Deps On Node Builtins".into()
            })
        );
        let ticket = ticket_uri("PROJ-123");
        assert_eq!(
            parse_uri(&ticket),
            Some(ResourceUri::Ticket {
                id: "PROJ-123".into()
            })
        );
        assert_eq!(
            parse_uri("ibis://logs/sources"),
            Some(ResourceUri::LogSources)
        );
        // Kind segment is case-normalized.
        assert_eq!(
            parse_uri("ibis://memory/Decision/memory:abc123"),
            parse_uri("ibis://memory/decision/memory:abc123")
        );
    }

    #[test]
    fn uri_parse_rejects_malformed() {
        for uri in [
            "ibis://guide",
            "ibis://memory/decision",           // missing id
            "ibis://memory/decision/",          // empty id
            "ibis://memory/unknown/memory:abc", // unknown kind
            "ibis://memory/decision/a/b",       // id with slash
            "ibis://rules/",                    // empty name
            "ibis://rules/a/b",                 // name with slash
            "ibis://ticket/",                   // empty id
            "ibis://ticket/a/b",                // id with slash
            "https://example.com",              // foreign scheme
            "ibis://other/x",                   // unknown surface
        ] {
            assert!(parse_uri(uri).is_none(), "{uri} must not parse");
        }
    }

    #[test]
    fn task_json_uses_plain_record_id() {
        use ibis_db::value::{Datetime, RecordId, RecordIdKey};
        let now = Datetime::from(chrono::Utc::now());
        let row = crate::tasks::TaskRow {
            id: RecordId {
                table: "task".into(),
                key: RecordIdKey::String("0123456789abcdef0123456789abcdef".into()),
            },
            kind: "memory_consolidate".into(),
            status: "queued".into(),
            project: Some("p".into()),
            params: None,
            checkpoint: None,
            active_key: Some("memory_consolidate:p".into()),
            lease_owner: None,
            lease_epoch: 0,
            lease_expires_at: None,
            claims: 0,
            recoveries: 0,
            cancel_requested: false,
            error: None,
            requested_by: None,
            created_at: now,
            updated_at: now,
            claimed_at: None,
            finished_at: None,
        };
        let value = task_json(&row).expect("task json");
        assert_eq!(value["id"], "task:0123456789abcdef0123456789abcdef");
        assert_eq!(value["cancel"]["method"], "tasks/cancel");
        assert_eq!(
            value["cancel"]["task_id"],
            "task:0123456789abcdef0123456789abcdef"
        );
    }

    /// WQ-8 S6: the task resource carries the agent checkpoint (backend,
    /// session id, turn and vendor usage) so a client can resume/inspect a
    /// delegated run without a private channel.
    #[test]
    fn task_json_includes_the_agent_checkpoint() {
        use ibis_db::value::{Datetime, RecordId, RecordIdKey};
        use ibis_optimization::tasks::{AgentCheckpoint, AgentUsageRecord, TaskCheckpoint};
        let now = Datetime::from(chrono::Utc::now());
        let row = crate::tasks::TaskRow {
            id: RecordId {
                table: "task".into(),
                key: RecordIdKey::String("0123456789abcdef0123456789abcdef".into()),
            },
            kind: "agent_run".into(),
            status: "running".into(),
            project: Some("C:/repo".into()),
            params: None,
            checkpoint: Some(TaskCheckpoint {
                agent: Some(AgentCheckpoint {
                    backend: "opencode".into(),
                    session_id: "ses-1".into(),
                    turn: 3,
                    usage: Some(AgentUsageRecord {
                        input_tokens: 10,
                        output_tokens: 5,
                        quota: "free".into(),
                        ..Default::default()
                    }),
                    tool_events: vec!["read(README.md)".into()],
                    last_text: "done".into(),
                    cancelled: false,
                }),
                ..Default::default()
            }),
            active_key: Some("agent_run:c:/repo".into()),
            lease_owner: Some("runner".into()),
            lease_epoch: 1,
            lease_expires_at: None,
            claims: 1,
            recoveries: 0,
            cancel_requested: false,
            error: None,
            requested_by: Some("test".into()),
            created_at: now,
            updated_at: now,
            claimed_at: None,
            finished_at: None,
        };
        let value = task_json(&row).expect("task json");
        assert_eq!(value["kind"], "agent_run");
        assert_eq!(value["checkpoint"]["agent"]["backend"], "opencode");
        assert_eq!(value["checkpoint"]["agent"]["session_id"], "ses-1");
        assert_eq!(value["checkpoint"]["agent"]["turn"], 3);
        assert_eq!(value["checkpoint"]["agent"]["usage"]["input_tokens"], 10);
        assert_eq!(
            value["checkpoint"]["agent"]["tool_events"][0],
            "read(README.md)"
        );
    }

    #[test]
    fn task_uris_parse() {
        assert_eq!(parse_uri("ibis://tasks"), Some(ResourceUri::Tasks));
        let id = "0123456789abcdef0123456789abcdef";
        let parsed = parse_uri(&format!("ibis://tasks/{id}")).expect("task uri");
        assert!(matches!(parsed, ResourceUri::Task { .. }));
        assert!(parse_uri("ibis://tasks/not-a-task").is_none());
        assert!(parse_uri("ibis://tasks/a/b").is_none());
    }

    #[test]
    fn log_source_uris_parse() {
        assert_eq!(
            parse_uri("ibis://logs/sources"),
            Some(ResourceUri::LogSources)
        );
        assert_eq!(
            parse_uri("ibis://logs/sources/log_source:⟨abc⟩"),
            Some(ResourceUri::LogSource {
                id: "log_source:⟨abc⟩".into()
            })
        );
        assert!(parse_uri("ibis://logs/sources/a/b").is_none());
        assert!(parse_uri("ibis://logs").is_none());
    }

    #[test]
    fn health_uris_parse() {
        assert_eq!(parse_uri("ibis://health"), Some(ResourceUri::Health));
        assert_eq!(
            parse_uri("ibis://health/ibis-assistant"),
            Some(ResourceUri::HealthProject {
                project: "ibis-assistant".into()
            })
        );
        assert!(parse_uri("ibis://health/").is_none());
        assert!(parse_uri("ibis://health/a/b").is_none());
    }

    #[test]
    fn templates_table_has_the_f04_rows_plus_health() {
        let templates = resource_templates();
        assert_eq!(templates.len(), 6);
        let mut uris: Vec<&str> = templates.iter().map(|t| t.uri_template.as_str()).collect();
        uris.sort_unstable();
        assert_eq!(
            uris,
            [
                HEALTH_PROJECT_TEMPLATE,
                LOG_SOURCE_TEMPLATE,
                MEMORY_TEMPLATE,
                RULES_TEMPLATE,
                TASKS_TEMPLATE,
                TICKET_TEMPLATE
            ]
            .map(|s| s as &str)
        );
        for t in &templates {
            assert_eq!(t.mime_type.as_deref(), Some("application/json"));
            assert!(t.title.is_some(), "{} title", t.uri_template);
            assert!(
                t.description
                    .as_deref()
                    .map(|d| d.len() > 20)
                    .unwrap_or(false),
                "{} description",
                t.uri_template
            );
        }
    }

    #[tokio::test]
    async fn registry_subscribe_fire_and_removal() {
        let registry = ResourceSubscriptions::default();
        let fired = Arc::new(Mutex::new(Vec::<String>::new()));
        let fired_for_notify = fired.clone();
        let notify: NotifyFn = Arc::new(move |uri: String| {
            let fired = fired_for_notify.clone();
            async move {
                fired.lock().unwrap().push(uri);
            }
            .boxed()
        });
        let token = registry.subscribe("ibis://memory/decision/m1", 7, notify);
        assert_eq!(registry.subscriber_count(), 1);

        registry.fire("ibis://memory/gotcha/other").await; // no match
        assert!(fired.lock().unwrap().is_empty());
        registry.fire("ibis://memory/decision/m1").await;
        assert_eq!(
            fired.lock().unwrap().as_slice(),
            ["ibis://memory/decision/m1"]
        );

        // Same-connection re-subscribe replaces; old token is inert.
        let fired2 = Arc::new(Mutex::new(Vec::<String>::new()));
        let fired2_clone = fired2.clone();
        let notify2: NotifyFn = Arc::new(move |uri: String| {
            let fired = fired2_clone.clone();
            async move {
                fired.lock().unwrap().push(uri);
            }
            .boxed()
        });
        registry.subscribe("ibis://memory/decision/m1", 7, notify2);
        assert_eq!(registry.subscriber_count(), 1);
        registry.unsubscribe_token(token); // stale token is a no-op
        registry.fire("ibis://memory/decision/m1").await;
        assert_eq!(
            fired2.lock().unwrap().as_slice(),
            ["ibis://memory/decision/m1"]
        );
        assert!(
            fired.lock().unwrap().len() == 1,
            "replaced subscriber not fired twice"
        );

        // Legacy-style unsubscribe by (uri, conn) removes the registration.
        registry.unsubscribe("ibis://memory/decision/m1", 7);
        assert_eq!(registry.subscriber_count(), 0);
        registry.fire("ibis://memory/decision/m1").await;
        assert_eq!(
            fired2.lock().unwrap().len(),
            1,
            "no delivery after unsubscribe"
        );
    }

    #[tokio::test]
    async fn registry_listen_tokens_remove_their_rows() {
        let registry = ResourceSubscriptions::default();
        let hits = Arc::new(Mutex::new(Vec::<String>::new()));
        let notify: NotifyFn = {
            let hits = hits.clone();
            Arc::new(move |uri: String| {
                let hits = hits.clone();
                async move {
                    hits.lock().unwrap().push(uri);
                }
                .boxed()
            })
        };
        let token = registry.subscribe("ibis://ticket/PROJ-1", 0, notify);
        registry.unsubscribe_token(token);
        assert_eq!(registry.subscriber_count(), 0);
        registry.fire("ibis://ticket/PROJ-1").await;
        assert!(hits.lock().unwrap().is_empty());
    }
}
