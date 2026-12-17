//! WQ-15 — live topology report.
//!
//! One read-only JSON surface for the VS Code Runtime panel and any operator:
//!
//! - `server`: role, version, uptime, mode/port, duties, lease/peer counts;
//! - `clients`: initialized MCP sessions with client name/version, transport,
//!   actor, call/error counters and last activity;
//! - `database`: mode, connected/sidecar flags, latency, size/journal, tables;
//! - `ai`: reasoning/embedding roles, configured endpoints (no secrets),
//!   per `provider/model` counters from the process-wide AI metrics, and the
//!   aggregate call/error/token/latency figures;
//! - `health`: status, summary, advice and warnings.
//!
//! All fields are content-free. The same trust gate as the health report and
//! the activity stream protects the endpoint.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use ibis_core::config::DbMode;
use ibis_core::health::{HealthSection, MetricLabelKey, MetricName};
use ibis_db::executor::Vars;
use serde_json::{json, Value};

use crate::health::surface::{self, HealthReport, StatusSection};
use crate::mcp_clients::ForgetOutcome;
use crate::state::AppState;
use crate::topology::TopologyRuntime;

#[derive(Clone)]
struct TopologyState {
    state: Arc<AppState>,
    topology: Arc<TopologyRuntime>,
    /// Embedded DB directory size, cached for 60 s (filesystem walk).
    db_size: Arc<Mutex<Option<(Instant, u64)>>>,
}

/// `GET /api/v1/topology` — the live topology snapshot.
pub fn router(state: Arc<AppState>, topology: Arc<TopologyRuntime>) -> Router {
    Router::new()
        .route("/api/v1/topology", get(handler))
        .route("/api/v1/topology/clients/{id}/forget", post(forget_handler))
        .layer(middleware::from_fn(crate::health::http::require_trusted))
        .with_state(TopologyState {
            state,
            topology,
            db_size: Arc::new(Mutex::new(None)),
        })
}

/// `POST /api/v1/topology/clients/{id}/forget` — drops a stale MCP session
/// from the registry. A connected session is never removed from the UI (409),
/// so "Forget stale" cannot hide a live client.
async fn forget_handler(Path(id): Path<String>) -> impl IntoResponse {
    match crate::mcp_clients::global().forget_stale(&id) {
        ForgetOutcome::Forgotten => {
            (StatusCode::OK, Json(json!({ "forgotten": true, "id": id }))).into_response()
        }
        ForgetOutcome::Missing => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "client session not found", "id": id })),
        )
            .into_response(),
        ForgetOutcome::Connected => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "only stale sessions can be forgotten",
                "hint": "a connected client disappears when its session closes",
                "id": id,
            })),
        )
            .into_response(),
    }
}

async fn handler(State(state): State<TopologyState>) -> impl IntoResponse {
    let cfg = state.state.config();
    let runtime = state.topology.status().await;
    let liveness = surface::liveness(&state.state).await;
    let report = surface::build_report(&state.state, None, StatusSection::All, 20).await;
    let metrics = ibis_ai::Metrics::global().ai_lifetime();
    let clients = crate::mcp_clients::global().snapshot();
    let ai = state.state.ai();

    let tables: Vec<Value> = report
        .sections
        .get(&HealthSection::Storage)
        .map(|samples| {
            samples
                .iter()
                .filter(|sample| sample.name == MetricName::StorageTableRows)
                .filter_map(|sample| {
                    sample
                        .labels
                        .get(&MetricLabelKey::Table)
                        .map(|table| json!({ "table": table, "rows": sample.value }))
                })
                .collect()
        })
        .unwrap_or_default();

    let journal_bytes = metric_value(&report, MetricName::StorageDbJournalBytes);
    let db_latency = live_db_latency(&state.state).await;
    let db_size = live_db_size(&state).await;

    let endpoints: Vec<Value> = cfg
        .ai
        .endpoints
        .iter()
        .map(|(name, endpoint)| {
            json!({
                "name": name,
                "kind": endpoint.kind.clone(),
                "models": {
                    "chat": endpoint.models.chat.clone(),
                    "embed": endpoint.models.embed.clone(),
                },
                "cost": endpoint.cost.clone(),
                "origin": endpoint.origin.clone(),
                "host": endpoint_host(&endpoint.base_url),
            })
        })
        .collect();
    let provider_rows: Vec<Value> = metrics
        .providers
        .iter()
        .map(|(id, row)| {
            json!({
                "id": provider_label(id, &cfg),
                "raw": id,
                "calls": row.calls,
                "errors": row.errors,
                "tokens": row.tokens,
                "latency_p50_ms": row.latency_p50_ms,
                "latency_p95_ms": row.latency_p95_ms,
            })
        })
        .collect();

    let server = json!({
        "role": runtime.role,
        "version": crate::mcp_server::VERSION,
        "uptime_secs": surface::process_uptime_secs(),
        "owner": runtime.this.owner,
        "pid": runtime.this.pid,
        "mode": cfg.mode.clone(),
        "runtime_mode": cfg.runtime_mode.clone(),
        "port": cfg.port,
        "bind_address": cfg.bind_address.clone(),
        "duties": runtime.this.duties,
        "leases": runtime.leases.len(),
        "peers": runtime.peers.len(),
        "warnings": runtime.warnings,
    });
    let database = json!({
        "mode": cfg.db.mode.clone(),
        "connected": liveness.checks.db,
        "sidecar": liveness.checks.sidecar,
        "ai_ready": liveness.checks.ai,
        "latency_ms": db_latency,
        "size_bytes": db_size,
        "journal_bytes": journal_bytes,
        "tables": tables,
        "warnings": report.warnings.clone(),
    });
    let ai_report = json!({
        "reasoning": {
            "provider": cfg.ai.reasoning.provider.clone(),
            "model": cfg.ai.reasoning.model.clone(),
            "functional": ai.is_functional(),
        },
        "embedding": {
            "provider": cfg.ai.embedding.provider.clone(),
            "model": cfg.ai.embedding.model.clone(),
            "endpoint": cfg.ai.embedding.endpoint.clone(),
            "dimensions": cfg.ai.embedding.dimensions,
            "functional": ai.is_embedding_functional(),
        },
        "endpoints": endpoints,
        "providers": provider_rows,
        "calls": metrics.calls,
        "errors": metrics.errors,
        "tokens": metrics.tokens,
        "fallbacks": metrics.fallbacks,
        "latency_p50_ms": metrics.latency_p50_ms,
        "latency_p95_ms": metrics.latency_p95_ms,
    });
    let health = json!({
        "status": report.status,
        "enabled": report.enabled,
        "advice_enabled": report.advice_enabled,
        "generated_at": report.generated_at,
        "version": report.version,
        "summary": report.summary,
        "advice": report.advice,
        "warnings": report.warnings,
    });

    Json(json!({
        "generated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "server": server,
        "clients": clients,
        "database": database,
        "ai": ai_report,
        "health": health,
    }))
}

fn metric_value(report: &HealthReport, name: MetricName) -> Option<f64> {
    report
        .sections
        .values()
        .flat_map(|samples| samples.iter())
        .find(|sample| sample.name == name)
        .map(|sample| sample.value)
}

/// Times one `RETURN 1;` round trip so the DB card is live even when the
/// health collector has not run (or its snapshot is stale).
async fn live_db_latency(state: &Arc<AppState>) -> Option<f64> {
    let db = state.db()?;
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_millis(500),
        db.smart_query("RETURN 1;", Vars::new()),
    )
    .await;
    match result {
        Ok(Ok(_)) => Some(started.elapsed().as_secs_f64() * 1_000.0),
        _ => None,
    }
}

/// Size of the embedded DB directory, cached for 60 s. A remote DB returns
/// `None` (its storage is not local).
async fn live_db_size(state: &TopologyState) -> Option<u64> {
    let cfg = state.state.config();
    if !matches!(cfg.db.resolve_mode().0, DbMode::Embedded) {
        return None;
    }
    let path = cfg.db_data_path.trim().to_string();
    if path.is_empty() {
        return None;
    }
    if let Ok(cache) = state.db_size.lock() {
        if let Some((at, bytes)) = *cache {
            if at.elapsed() < Duration::from_secs(60) {
                return Some(bytes);
            }
        }
    }
    let bytes = tokio::time::timeout(
        Duration::from_millis(900),
        tokio::task::spawn_blocking(move || directory_bytes(std::path::Path::new(&path))),
    )
    .await
    .ok()
    .and_then(Result::ok)?;
    if let Ok(mut cache) = state.db_size.lock() {
        *cache = Some((Instant::now(), bytes));
    }
    Some(bytes)
}

/// Recursive directory size with a hard entry cap so a huge tree cannot stall
/// the request path.
fn directory_bytes(path: &std::path::Path) -> u64 {
    const MAX_ENTRIES: usize = 20_000;
    let mut total = 0u64;
    let mut seen = 0usize;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > MAX_ENTRIES {
                return total;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                stack.push(entry.path());
            } else {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    total
}

/// Adds the configured model to a bare provider id (`ollama` ->
/// `ollama/nomic-embed-text`) so the panel reads like the AI settings. An id
/// that already carries a model is left untouched.
fn provider_label(id: &str, cfg: &ibis_core::config::Config) -> String {
    if id.contains('/') {
        return id.to_string();
    }
    let embedding = cfg.ai.embedding.provider.trim();
    let embedding_model = cfg.ai.embedding.model.trim();
    if id == embedding && !embedding_model.is_empty() {
        return format!("{id}/{embedding_model}");
    }
    let reasoning = cfg.ai.reasoning.provider.trim();
    let reasoning_model = cfg.ai.reasoning.model.trim();
    if id == reasoning && !reasoning_model.is_empty() && reasoning_model != "auto" {
        return format!("{id}/{reasoning_model}");
    }
    id.to_string()
}

/// Host (and port) of a configured endpoint; the path/query are dropped so a
/// credential in a URL can never reach the UI.
fn endpoint_host(base_url: &str) -> String {
    let raw = base_url.trim();
    if raw.is_empty() {
        return String::new();
    }
    let without_scheme = raw.split("://").nth(1).unwrap_or(raw);
    without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .to_string()
}
