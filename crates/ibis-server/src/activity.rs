//! WQ-15 — live activity bus.
//!
//! One process-wide ring of content-free activity events plus a broadcast
//! channel. The tool dispatcher, the MCP progress reporter, the E16 task
//! events and the memory write paths feed it; the VS Code extension consumes
//! it over SSE (`GET /api/v1/activity/stream`) and the MCP resource
//! `ibis://activity`.
//!
//! Content-free by construction: an event carries ids, tool names, project
//! keys, statuses, counters and percentages — never memory text, log lines or
//! absolute paths. The bus is intentionally process-local: a team server has
//! one writer per process and the UI attaches to the process that owns the
//! work.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{SecondsFormat, Utc};
use futures::stream::{self, Stream};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use crate::state::AppState;

/// Ring capacity: enough for a working session, bounded memory.
const RING_CAPACITY: usize = 500;
/// Broadcast capacity: SSE subscribers that fall behind get a resync.
const BROADCAST_CAPACITY: usize = 256;
/// Default snapshot size.
const DEFAULT_LIMIT: usize = 100;
/// Hard snapshot cap.
const MAX_LIMIT: usize = 500;

static BUS: OnceLock<ActivityBus> = OnceLock::new();

/// A project label safe for the activity ring: display names/keys pass
/// through, absolute paths are reduced to their last segment.
pub(crate) fn safe_project(project: Option<&str>) -> Option<String> {
    let value = project?.trim();
    if value.is_empty() {
        return None;
    }
    if value.contains('/') || value.contains('\\') || value.contains(':') {
        value
            .rsplit(['/', '\\'])
            .find(|segment| !segment.is_empty())
            .map(str::to_string)
    } else {
        Some(value.to_string())
    }
}

/// Bound free-text fields so a tool error cannot flood the ring.
fn bounded(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

/// Redact absolute paths from free-text fields (Windows drive paths, UNC
/// paths and POSIX paths). The ring is content-free: a tool error may carry a
/// `logs_root` path or a repository path, and the UI only needs the reason.
fn sanitize_text(value: &str) -> String {
    static PATH_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = PATH_RE.get_or_init(|| {
        regex::Regex::new(r#"(?i)([a-z]:\\[^\s"']+|\\\\[^\s"']+|(?:/[^\s"']+)+)"#)
            .expect("activity path regex")
    });
    bounded(re.replace_all(value, "<path>").trim(), 300)
}

/// Whether a tool call is worth a live activity event. Read-only browse and
/// polling tools are excluded: the tree and the status bar call them on a
/// cadence, and the Activity view is for actions, not reads.
pub fn tool_is_relevant(name: &str) -> bool {
    !matches!(
        name,
        "system_status"
            | "settings_get"
            | "settings_open_ui"
            | "memory_list"
            | "memory_search"
            | "memory_expand"
            | "memory_workstream_list"
            | "memory_workstreams"
            | "memory_history"
            | "memory_export"
            | "memory_insights"
            | "get_rules"
            | "get_working_state"
            | "load_session_context"
            | "recent_failures"
            | "why_changed"
            | "knowledge_diff"
            | "as_of_project"
            | "ask_project"
            | "find_dead_code"
            | "analyze_blast_radius"
            | "ticket_get_capabilities"
            | "ticket_search"
            | "ticket_search_my"
            | "ticket_get"
            | "ticket_list_statuses"
            | "ticket_search_users"
            | "ticket_list_projects"
    )
}

/// The process-wide bus. Lazy: the first event or HTTP request creates it.
pub fn global() -> &'static ActivityBus {
    BUS.get_or_init(ActivityBus::new)
}

/// One progress sample (MCP `notifications/progress` shape).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivityProgress {
    pub done: u64,
    pub total: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Content-free references to the objects an event touches.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivityRefs {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_file: Option<String>,
}

/// The explicit cancellation path advertised on an event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActivityCancel {
    pub method: String,
    pub id: String,
}

/// One activity event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActivityEvent {
    /// Monotonic sequence number (`since` / SSE `Last-Event-ID`).
    pub seq: u64,
    pub id: String,
    pub ts: String,
    /// `tool` | `task` | `memory` | `log_analysis` | `log_source` | `health` | `worker`
    pub kind: String,
    /// `queued` | `running` | `ok` | `error` | `cancelled`
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// Initialized MCP session id that called the tool (`client_id` in the UI).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Human client label (name/version or the HTTP `User-Agent` hint).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<ActivityProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub refs: ActivityRefs,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel: Option<ActivityCancel>,
}

impl ActivityEvent {
    fn new(seq: u64, id: String, kind: &str, status: &str, title: String) -> Self {
        Self {
            seq,
            id,
            ts: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            kind: kind.to_string(),
            status: status.to_string(),
            tool: None,
            actor: None,
            client_id: None,
            client_name: None,
            project: None,
            title,
            message: None,
            progress: None,
            error: None,
            refs: ActivityRefs::default(),
            cancel: None,
        }
    }

    /// The event is terminal (no more progress expected).
    pub fn is_terminal(&self) -> bool {
        matches!(self.status.as_str(), "ok" | "error" | "cancelled")
    }
}

/// Query filter shared by the snapshot endpoint and the SSE stream.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ActivityQuery {
    /// Return events with `seq > since`.
    #[serde(default)]
    pub since: Option<u64>,
    /// Max events (snapshot only).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Exact status filter (`running`, `queued`, `ok`, `error`, `cancelled`).
    #[serde(default)]
    pub status: Option<String>,
    /// Exact kind filter.
    #[serde(default)]
    pub kind: Option<String>,
    /// Exact project filter.
    #[serde(default)]
    pub project: Option<String>,
    /// Exact actor filter (`agent:copilot`, `fabio@example.com`).
    #[serde(default)]
    pub actor: Option<String>,
    /// Client filter: session id or client name (case-insensitive).
    #[serde(default)]
    pub client: Option<String>,
    /// Only non-terminal events (the "in progress" view).
    #[serde(default)]
    pub active: Option<bool>,
}

/// Whether an event belongs to a client filter: the session id or the client
/// name matches (case-insensitive).
fn client_matches(event: &ActivityEvent, needle: &str) -> bool {
    event
        .client_id
        .as_deref()
        .map(|value| value.to_lowercase() == needle)
        .unwrap_or(false)
        || event
            .client_name
            .as_deref()
            .map(|value| value.to_lowercase() == needle)
            .unwrap_or(false)
}

impl ActivityQuery {
    fn matches(&self, event: &ActivityEvent) -> bool {
        if let Some(since) = self.since {
            if event.seq <= since {
                return false;
            }
        }
        if let Some(status) = &self.status {
            if !status.is_empty() && &event.status != status {
                return false;
            }
        }
        if let Some(kind) = &self.kind {
            if !kind.is_empty() && &event.kind != kind {
                return false;
            }
        }
        if let Some(project) = &self.project {
            if !project.is_empty() && event.project.as_deref() != Some(project.as_str()) {
                return false;
            }
        }
        if let Some(actor) = &self.actor {
            if !actor.is_empty() && event.actor.as_deref() != Some(actor.as_str()) {
                return false;
            }
        }
        if let Some(client) = &self.client {
            let needle = client.trim().to_lowercase();
            if !needle.is_empty() && !client_matches(event, &needle) {
                return false;
            }
        }
        !(self.active.unwrap_or(false) && event.is_terminal())
    }

    fn limit(&self) -> usize {
        self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
    }
}

/// The bus: bounded ring + broadcast.
pub struct ActivityBus {
    ring: Mutex<VecDeque<ActivityEvent>>,
    tx: broadcast::Sender<ActivityEvent>,
    seq: AtomicU64,
}

impl ActivityBus {
    fn new() -> Self {
        let (tx, _rx) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            ring: Mutex::new(VecDeque::with_capacity(RING_CAPACITY)),
            tx,
            seq: AtomicU64::new(1),
        }
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    fn push(&self, mut event: ActivityEvent) -> ActivityEvent {
        event.seq = self.next_seq();
        if event.id.is_empty() {
            event.id = format!("act_{}", uuid::Uuid::new_v4().simple());
        }
        if event.ts.is_empty() {
            event.ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        }
        {
            let mut ring = self.ring.lock().unwrap();
            if ring.len() >= RING_CAPACITY {
                ring.pop_front();
            }
            ring.push_back(event.clone());
        }
        // A send error only means "no subscribers"; the ring stays authoritative.
        let _ = self.tx.send(event.clone());
        event
    }

    /// Starts a running event and returns its id.
    #[allow(clippy::too_many_arguments)]
    pub fn begin(
        &self,
        kind: &str,
        title: String,
        tool: Option<&str>,
        actor: Option<&str>,
        project: Option<&str>,
        client_id: Option<&str>,
        client_name: Option<&str>,
    ) -> String {
        let seq = 0;
        let id = format!("act_{}", uuid::Uuid::new_v4().simple());
        let mut event = ActivityEvent::new(seq, id.clone(), kind, "running", title);
        event.tool = tool.map(str::to_string);
        event.actor = actor.map(str::to_string);
        event.client_id = client_id.map(str::to_string);
        event.client_name = client_name
            .map(|value| bounded(value.trim(), 80))
            .filter(|value| !value.is_empty());
        event.project = safe_project(project);
        // `push` assigns a fresh seq; keep the id we just minted.
        self.push(event);
        id
    }

    /// Updates progress/message on a running event.
    pub fn progress(&self, id: &str, done: u64, total: u64, message: &str) {
        let mut updated = None;
        {
            let mut ring = self.ring.lock().unwrap();
            if let Some(event) = ring.iter_mut().find(|event| event.id == id) {
                let message = sanitize_text(message);
                event.seq = self.next_seq();
                event.progress = Some(ActivityProgress {
                    done,
                    total,
                    message: Some(message.clone()).filter(|value| !value.is_empty()),
                });
                event.message = Some(message).filter(|value| !value.is_empty());
                updated = Some(event.clone());
            }
        }
        if let Some(event) = updated {
            let _ = self.tx.send(event);
        }
    }

    /// Marks an event terminal.
    pub fn finish(&self, id: &str, status: &str, error: Option<&str>) {
        let mut updated = None;
        {
            let mut ring = self.ring.lock().unwrap();
            if let Some(event) = ring.iter_mut().find(|event| event.id == id) {
                event.seq = self.next_seq();
                event.status = status.to_string();
                event.error = error.map(sanitize_text).filter(|value| !value.is_empty());
                if event.status == "ok" {
                    event.error = None;
                }
                updated = Some(event.clone());
            }
        }
        if let Some(event) = updated {
            let _ = self.tx.send(event);
        }
    }

    /// Emits a fully-formed event (memory/task/log/health/worker).
    pub fn emit(&self, event: ActivityEvent) -> ActivityEvent {
        self.push(event)
    }

    /// Convenience: a terminal one-shot event.
    pub fn emit_once(
        &self,
        kind: &str,
        status: &str,
        title: String,
        tool: Option<&str>,
        actor: Option<&str>,
        project: Option<&str>,
    ) -> ActivityEvent {
        let seq = 0;
        let id = format!("act_{}", uuid::Uuid::new_v4().simple());
        let mut event = ActivityEvent::new(seq, id, kind, status, title);
        event.tool = tool.map(str::to_string);
        event.actor = actor.map(str::to_string);
        event.project = safe_project(project);
        self.push(event)
    }

    /// Attaches a memory id to an existing tool event (used by tools whose
    /// result carries `{id}` — working state, capture, rule, design note).
    pub fn attach_memory(&self, activity_id: &str, memory_id: &str) {
        let mut updated = None;
        {
            let mut ring = self.ring.lock().unwrap();
            if let Some(event) = ring.iter_mut().find(|event| event.id == activity_id) {
                event.refs.memory_id = Some(memory_id.to_string());
                event.seq = self.next_seq();
                updated = Some(event.clone());
            }
        }
        if let Some(event) = updated {
            let _ = self.tx.send(event);
        }
    }

    /// Emits a new/updated memory event. The title is a short label; the
    /// memory content never enters the bus.
    pub fn memory_added(&self, memory_id: &str, kind: &str, title: &str, project: Option<&str>) {
        let seq = 0;
        let id = format!("act_{}", uuid::Uuid::new_v4().simple());
        let label = if title.trim().is_empty() {
            kind.to_string()
        } else {
            format!(
                "{kind} · {}",
                sanitize_text(title.trim())
                    .chars()
                    .take(120)
                    .collect::<String>()
            )
        };
        let mut event = ActivityEvent::new(seq, id, "memory", "ok", label);
        event.tool = Some("memory_add".to_string());
        event.project = safe_project(project);
        event.refs.memory_id = Some(memory_id.to_string());
        self.push(event);
    }

    /// Emits the activity projection of an E16 task state change. The native
    /// statuses (`queued`/`running`/`completed`/`failed`/`cancelled`) map to
    /// the UI statuses; `completed` becomes `ok`.
    pub fn task_changed(
        &self,
        task_id: &str,
        kind: &str,
        status: &str,
        project: Option<&str>,
        message: Option<&str>,
        error: Option<&str>,
    ) {
        let ui_status = match status {
            "completed" => "ok",
            "failed" => "error",
            "cancelled" => "cancelled",
            "queued" => "queued",
            _ => "running",
        };
        let project = safe_project(project);
        let title = match &project {
            Some(project) => format!("{kind} · {project}"),
            None => format!("{kind} · task"),
        };
        let message = message.map(sanitize_text);
        let error = error.map(sanitize_text);
        let cancel = if matches!(ui_status, "queued" | "running") {
            Some(ActivityCancel {
                method: "tasks/cancel".to_string(),
                id: task_id.to_string(),
            })
        } else {
            None
        };
        // One row per task: a heartbeat/checkpoint updates the existing event
        // instead of appending a duplicate.
        let mut updated = None;
        {
            let mut ring = self.ring.lock().unwrap();
            if let Some(event) = ring
                .iter_mut()
                .rev()
                .find(|event| event.refs.task_id.as_deref() == Some(task_id))
            {
                event.status = ui_status.to_string();
                event.seq = self.next_seq();
                event.title = title.clone();
                event.project = project.clone();
                event.message = message.clone();
                event.error = error.clone();
                event.cancel = cancel.clone();
                updated = Some(event.clone());
            }
        }
        if let Some(event) = updated {
            let _ = self.tx.send(event);
            return;
        }
        let seq = 0;
        let id = format!("act_{}", uuid::Uuid::new_v4().simple());
        let mut event = ActivityEvent::new(seq, id, "task", ui_status, title);
        event.tool = Some(kind.to_string());
        event.project = project;
        event.message = message;
        event.error = error;
        event.refs.task_id = Some(task_id.to_string());
        event.cancel = cancel;
        self.push(event);
    }

    /// Snapshot, oldest first.
    pub fn list(&self, query: &ActivityQuery) -> Vec<ActivityEvent> {
        let ring = self.ring.lock().unwrap();
        let mut events: Vec<ActivityEvent> = ring
            .iter()
            .filter(|event| query.matches(event))
            .cloned()
            .collect();
        let limit = query.limit();
        if events.len() > limit {
            events = events.split_off(events.len() - limit);
        }
        events
    }

    /// One event by id.
    pub fn get(&self, id: &str) -> Option<ActivityEvent> {
        let ring = self.ring.lock().unwrap();
        ring.iter().find(|event| event.id == id).cloned()
    }

    /// Removes every event (tests).
    pub fn clear(&self) {
        self.ring.lock().unwrap().clear();
    }

    /// Subscribes to live events.
    pub fn subscribe(&self) -> broadcast::Receiver<ActivityEvent> {
        self.tx.subscribe()
    }
}

/// `GET /api/v1/activity` — snapshot.
async fn list_handler(Query(query): Query<ActivityQuery>) -> impl IntoResponse {
    let events = global().list(&query);
    Json(serde_json::json!({
        "generated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "events": events,
    }))
}

/// `GET /api/v1/activity/stream` — SSE: one `snapshot` event, then `activity`.
async fn stream_handler(
    Query(query): Query<ActivityQuery>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = global().subscribe();
    let initial = global().list(&query);
    let filter = query;
    let state = (rx, filter, Some(initial));
    let stream = stream::unfold(state, |(mut rx, filter, initial)| async move {
        if let Some(events) = initial {
            let data = serde_json::to_string(&events).unwrap_or_else(|_| "[]".to_string());
            let event = Event::default().event("snapshot").data(data);
            return Some((Ok(event), (rx, filter, None)));
        }
        loop {
            match rx.recv().await {
                Ok(event) if filter.matches(&event) => {
                    let data = serde_json::to_string(&event).unwrap_or_default();
                    let sse = Event::default()
                        .event("activity")
                        .id(event.seq.to_string())
                        .data(data);
                    return Some((Ok(sse), (rx, filter, None)));
                }
                Ok(_) => continue,
                Err(RecvError::Lagged(_)) => {
                    let data = serde_json::to_string(&global().list(&filter))
                        .unwrap_or_else(|_| "[]".to_string());
                    let sse = Event::default().event("resync").data(data);
                    return Some((Ok(sse), (rx, filter, None)));
                }
                Err(RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ibis-activity"),
    )
}

/// `POST /api/v1/activity/{id}/cancel` — cancels the E16 task behind an event.
async fn cancel_handler(
    State(state): State<std::sync::Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let Some(event) = global().get(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "activity event not found" })),
        )
            .into_response();
    };
    let Some(task_id) = event.refs.task_id.clone() else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "this activity is not cancellable in v1",
                "hint": "only durable E16 tasks can be cancelled; tool calls finish on their own",
            })),
        )
            .into_response();
    };
    let Some(tasks) = state.tasks() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "task store not connected" })),
        )
            .into_response();
    };
    match tasks.cancel(&task_id).await {
        Ok(crate::tasks::CancelOutcome::Signalled) | Ok(crate::tasks::CancelOutcome::Cancelled) => {
            global().finish(&id, "cancelled", None);
            Json(serde_json::json!({ "cancelled": true, "task_id": task_id })).into_response()
        }
        Ok(crate::tasks::CancelOutcome::Requested { .. }) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "cancelled": false,
                "requested": true,
                "task_id": task_id,
            })),
        )
            .into_response(),
        Ok(crate::tasks::CancelOutcome::AlreadyFinished { status }) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "task already finished",
                "status": status,
            })),
        )
            .into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response(),
    }
}

/// The activity HTTP surface, mounted next to `/api/v1/runtime/status`.
pub fn router(state: std::sync::Arc<AppState>) -> Router {
    Router::new()
        .route("/api/v1/activity", get(list_handler))
        .route("/api/v1/activity/stream", get(stream_handler))
        .route("/api/v1/activity/{id}/cancel", post(cancel_handler))
        // Same trust gate as the health report: the mux auth middleware only
        // stamps Credentials; a remote-untrusted peer must not read tool
        // activity or cancel a task.
        .layer(axum::middleware::from_fn(
            crate::health::http::require_trusted,
        ))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests share the process-wide bus; serialize them so `clear` is not
    /// racing another test's events.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn bus() -> &'static ActivityBus {
        let bus = global();
        bus.clear();
        bus
    }

    #[test]
    fn begin_progress_finish_roundtrip() {
        let _guard = TEST_LOCK.lock().unwrap();
        let bus = bus();
        let id = bus.begin(
            "tool",
            "analyze_logs · ibis".to_string(),
            Some("analyze_logs"),
            Some("agent:test"),
            Some("ibis"),
            None,
            None,
        );
        bus.progress(&id, 3, 10, "parsing");
        let event = bus.get(&id).expect("event");
        assert_eq!(event.status, "running");
        assert_eq!(event.progress.as_ref().unwrap().done, 3);
        assert_eq!(event.progress.as_ref().unwrap().total, 10);
        assert_eq!(event.actor.as_deref(), Some("agent:test"));

        bus.finish(&id, "ok", None);
        let event = bus.get(&id).expect("event");
        assert_eq!(event.status, "ok");
        assert!(event.error.is_none());
        assert!(event.is_terminal());
    }

    #[test]
    fn list_filters_and_limits() {
        let _guard = TEST_LOCK.lock().unwrap();
        let bus = bus();
        bus.emit_once(
            "tool",
            "ok",
            "a".into(),
            Some("memory_list"),
            None,
            Some("p1"),
        );
        bus.emit_once(
            "tool",
            "error",
            "b".into(),
            Some("memory_list"),
            None,
            Some("p2"),
        );
        bus.emit_once("task", "running", "c".into(), None, None, Some("p1"));

        let all = bus.list(&ActivityQuery::default());
        assert_eq!(all.len(), 3);

        let errors = bus.list(&ActivityQuery {
            status: Some("error".into()),
            ..Default::default()
        });
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].title, "b");

        let project = bus.list(&ActivityQuery {
            project: Some("p1".into()),
            ..Default::default()
        });
        assert_eq!(project.len(), 2);

        let active = bus.list(&ActivityQuery {
            active: Some(true),
            ..Default::default()
        });
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].title, "c");

        let since = bus.list(&ActivityQuery {
            since: Some(all[0].seq),
            ..Default::default()
        });
        assert_eq!(since.len(), 2);

        let limited = bus.list(&ActivityQuery {
            limit: Some(1),
            ..Default::default()
        });
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].title, "c");
    }

    #[test]
    fn client_fields_and_filters() {
        let _guard = TEST_LOCK.lock().unwrap();
        let bus = bus();
        let id = bus.begin(
            "tool",
            "analyze_logs".to_string(),
            Some("analyze_logs"),
            Some("agent:copilot"),
            Some("ibis"),
            Some("sess_abc"),
            Some("Visual Studio Code"),
        );
        bus.finish(&id, "ok", None);
        let event = bus.get(&id).expect("event");
        assert_eq!(event.client_id.as_deref(), Some("sess_abc"));
        assert_eq!(event.client_name.as_deref(), Some("Visual Studio Code"));

        let by_id = bus.list(&ActivityQuery {
            client: Some("SESS_ABC".into()),
            ..Default::default()
        });
        assert_eq!(by_id.len(), 1, "client id is case-insensitive");

        let by_name = bus.list(&ActivityQuery {
            client: Some("visual studio code".into()),
            ..Default::default()
        });
        assert_eq!(by_name.len(), 1, "client name is case-insensitive");

        let by_actor = bus.list(&ActivityQuery {
            actor: Some("agent:copilot".into()),
            ..Default::default()
        });
        assert_eq!(by_actor.len(), 1);

        let none = bus.list(&ActivityQuery {
            client: Some("other".into()),
            ..Default::default()
        });
        assert!(none.is_empty());
    }

    #[test]
    fn ring_is_bounded() {
        let _guard = TEST_LOCK.lock().unwrap();
        let bus = bus();
        for index in 0..(RING_CAPACITY + 25) {
            bus.emit_once("tool", "ok", format!("event-{index}"), None, None, None);
        }
        let events = bus.list(&ActivityQuery {
            limit: Some(MAX_LIMIT),
            ..Default::default()
        });
        assert_eq!(events.len(), RING_CAPACITY);
        assert!(events.last().unwrap().title.ends_with("524"));
    }

    #[test]
    fn event_json_is_content_free_and_roundtrips() {
        let _guard = TEST_LOCK.lock().unwrap();
        let bus = bus();
        let id = bus.begin(
            "memory",
            "memory_added · decision".to_string(),
            Some("memory_add"),
            Some("agent:test"),
            Some("ibis"),
            None,
            None,
        );
        bus.finish(&id, "ok", None);
        let event = bus.get(&id).expect("event");
        let json = serde_json::to_value(&event).expect("json");
        assert_eq!(json["kind"], "memory");
        assert_eq!(json["status"], "ok");
        assert!(json.get("content").is_none());
        let decoded: ActivityEvent = serde_json::from_value(json).expect("decode");
        assert_eq!(decoded.id, event.id);
    }

    #[test]
    fn free_text_redacts_absolute_paths_and_bounds() {
        let text =
            sanitize_text("failed reading C:\\Users\\fabio\\logs\\app.log and /home/fabio/app.log");
        assert!(text.contains("<path>"), "{text}");
        assert!(!text.contains("C:\\Users"), "{text}");
        assert!(!text.contains("/home/fabio"), "{text}");
        assert!(sanitize_text(&"x".repeat(1000)).chars().count() <= 300);
    }

    #[test]
    fn project_labels_drop_absolute_prefixes() {
        assert_eq!(
            safe_project(Some("ibis-assistant")).as_deref(),
            Some("ibis-assistant")
        );
        assert_eq!(
            safe_project(Some("C:\\repos\\ibis-assistant")).as_deref(),
            Some("ibis-assistant")
        );
        assert_eq!(safe_project(Some("   ")), None);
    }
}
