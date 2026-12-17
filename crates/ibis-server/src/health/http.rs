//! WQ-14 T1.4/T2.2 - HTTP health routes.
//!
//! - `GET /api/v1/health` is the unauthenticated liveness payload (no counts,
//!   no project data) and is the only path in the mux
//!   [`AUTH_ALLOWLIST`](ibis_httpserver::mux::AUTH_ALLOWLIST).
//! - `GET /api/v1/health/report` is authenticated: the loopback/credential
//!   trust check (the same `Credentials` the mux auth middleware stamps)
//!   gates the full snapshot + advice payload.
//! - T2.2 adds the Settings/CLI read surfaces (`/advice`, `/trend`) and the
//!   explicit-user actions (`/advice/{id}/ack|dismiss|apply`, `/probe`). All
//!   of them stay behind the same trust check; `/probe` is a bounded light
//!   snapshot refresh and never runs the full probe or the auto-safe executor.
//!
//! All routes are mounted beside `/api/v1/runtime/status` by `main.rs`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ibis_core::auth::Credentials;
use ibis_core::health::{
    AdviceRuleId, AdviceStatus, HealthAdvice, HealthAdviceMode, HealthScope, HealthStatus,
    MetricName, MetricSample, Severity,
};
use ibis_search::health::{AdviceQuery, MetricQuery};
use serde::{Deserialize, Serialize};

use crate::health::advice::{self, LifecycleAction};
use crate::health::collector;
use crate::health::surface::{self, StatusSection};
use crate::state::AppState;

/// The HTTP health router (absolute paths; mounted by the mux).
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/v1/health", get(liveness_handler))
        .route("/api/v1/health/report", get(report_handler))
        .route("/api/v1/health/advice", get(advice_list_handler))
        .route("/api/v1/health/advice/{id}/ack", post(ack_handler))
        .route("/api/v1/health/advice/{id}/dismiss", post(dismiss_handler))
        .route("/api/v1/health/advice/{id}/apply", post(apply_handler))
        .route("/api/v1/health/trend", get(trend_handler))
        .route("/api/v1/health/probe", post(probe_handler))
        .route("/api/v1/metrics", get(metrics_handler))
        .layer(middleware::from_fn(require_trusted))
        .with_state(state)
}

async fn liveness_handler(State(state): State<Arc<AppState>>) -> Response {
    Json(surface::liveness(&state).await).into_response()
}

async fn report_handler(State(state): State<Arc<AppState>>) -> Response {
    Json(surface::build_report(&state, None, StatusSection::All, 20).await).into_response()
}

fn json_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(serde_json::json!({
            "error": { "code": code, "message": message.into() }
        })),
    )
        .into_response()
}

fn read_timeout(state: &Arc<AppState>) -> Duration {
    let cfg = state.config();
    Duration::from_millis(cfg.health.query_timeout_ms.clamp(250, 10_000))
}

fn health_flags(state: &Arc<AppState>) -> (bool, bool) {
    let cfg = state.config();
    let enabled = cfg.health.enabled;
    let advice_enabled = enabled && cfg.health.advice.resolved_mode().0 != HealthAdviceMode::Off;
    (enabled, advice_enabled)
}

fn push_warning(warnings: &mut Vec<String>, warning: impl Into<String>) {
    let warning = warning.into();
    if !warnings.iter().any(|existing| existing == &warning) {
        warnings.push(warning);
    }
}

// ---------------------------------------------------------------------------
// Advice list (T2.2)
// ---------------------------------------------------------------------------

/// Query string for `GET /api/v1/health/advice`.
#[derive(Debug, Default, Deserialize)]
pub struct AdviceListParams {
    pub status: Option<String>,
    pub severity: Option<String>,
    pub rule: Option<String>,
    pub project: Option<String>,
    pub limit: Option<usize>,
}

/// `GET /api/v1/health/advice` payload.
#[derive(Debug, Clone, Serialize)]
pub struct AdviceListResponse {
    pub advice: Vec<HealthAdvice>,
    pub count: usize,
    pub advice_enabled: bool,
    pub warnings: Vec<String>,
}

fn parse_status_filter(raw: Option<&str>) -> Result<Option<AdviceStatus>, String> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(Some(AdviceStatus::Open)),
        Some(value) if value.eq_ignore_ascii_case("all") => Ok(None),
        Some(value) => AdviceStatus::parse(value)
            .map(Some)
            .ok_or_else(|| "unknown advice status".to_string()),
    }
}

fn parse_severity_filter(raw: Option<&str>) -> Result<Option<Severity>, String> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(value) => Severity::parse(value)
            .map(Some)
            .ok_or_else(|| "unknown advice severity".to_string()),
    }
}

fn parse_rule_filter(raw: Option<&str>) -> Result<Option<AdviceRuleId>, String> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(value) => AdviceRuleId::parse(value)
            .map(Some)
            .ok_or_else(|| "unknown advice rule".to_string()),
    }
}

async fn advice_list_handler(
    State(state): State<Arc<AppState>>,
    Query(params): Query<AdviceListParams>,
) -> Response {
    let (enabled, advice_enabled) = health_flags(&state);
    let mut warnings = Vec::new();
    if !enabled {
        push_warning(
            &mut warnings,
            "health.enabled=false: collector and probes are disabled",
        );
        return Json(AdviceListResponse {
            advice: Vec::new(),
            count: 0,
            advice_enabled: false,
            warnings,
        })
        .into_response();
    }
    if !advice_enabled {
        push_warning(&mut warnings, "health.advice.mode=off: advice is disabled");
        return Json(AdviceListResponse {
            advice: Vec::new(),
            count: 0,
            advice_enabled: false,
            warnings,
        })
        .into_response();
    }
    let status = match parse_status_filter(params.status.as_deref()) {
        Ok(status) => status,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, "invalid_status", message),
    };
    let severity = match parse_severity_filter(params.severity.as_deref()) {
        Ok(severity) => severity,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, "invalid_severity", message),
    };
    let rule = match parse_rule_filter(params.rule.as_deref()) {
        Ok(rule) => rule,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, "invalid_rule", message),
    };
    let limit = params.limit.unwrap_or(50).clamp(1, 200);
    let Some(db) = state.db() else {
        push_warning(&mut warnings, "database not connected");
        return Json(AdviceListResponse {
            advice: Vec::new(),
            count: 0,
            advice_enabled,
            warnings,
        })
        .into_response();
    };
    let cfg = state.config();
    let query = AdviceQuery {
        status,
        severity,
        rule,
        project: params
            .project
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|project| cfg.project_key(project)),
        include_global: true,
        limit,
    };
    let advice = match tokio::time::timeout(
        read_timeout(&state),
        ibis_search::health::list_advice(db.as_ref(), &query),
    )
    .await
    {
        Ok(Ok(advice)) => advice,
        Ok(Err(error)) => {
            tracing::warn!(
                "[HEALTH] advice list failed: {}",
                crate::health::safe_error(&error)
            );
            push_warning(&mut warnings, "health advice list failed");
            Vec::new()
        }
        Err(_) => {
            push_warning(&mut warnings, "health advice list timed out");
            Vec::new()
        }
    };
    Json(AdviceListResponse {
        count: advice.len(),
        advice,
        advice_enabled,
        warnings,
    })
    .into_response()
}

// ---------------------------------------------------------------------------
// Advice lifecycle (T2.2)
// ---------------------------------------------------------------------------

/// Optional body for an advice action. `note` is explicit user audit metadata
/// (one line, ≤ 500 chars); it is never collector output.
#[derive(Debug, Default, Deserialize)]
pub struct AdviceActionBody {
    #[serde(default)]
    pub note: Option<String>,
}

/// `POST /api/v1/health/advice/{id}/{ack|dismiss|apply}` payload.
#[derive(Debug, Clone, Serialize)]
pub struct AdviceActionResponse {
    pub id: String,
    pub action: &'static str,
    pub changed: bool,
    pub status: Option<AdviceStatus>,
    pub note: Option<String>,
}

fn lifecycle_name(action: LifecycleAction) -> &'static str {
    match action {
        LifecycleAction::Acknowledge => "ack",
        LifecycleAction::Dismiss => "dismiss",
        LifecycleAction::Apply => "apply",
        LifecycleAction::Expire => "expire",
    }
}

async fn ack_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<AdviceActionBody>>,
) -> Response {
    advice_action(state, id, body, LifecycleAction::Acknowledge).await
}

async fn dismiss_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<AdviceActionBody>>,
) -> Response {
    advice_action(state, id, body, LifecycleAction::Dismiss).await
}

async fn apply_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<AdviceActionBody>>,
) -> Response {
    advice_action(state, id, body, LifecycleAction::Apply).await
}

async fn advice_action(
    state: Arc<AppState>,
    id: String,
    body: Option<Json<AdviceActionBody>>,
    action: LifecycleAction,
) -> Response {
    let (enabled, advice_enabled) = health_flags(&state);
    if !enabled {
        return json_error(
            StatusCode::CONFLICT,
            "disabled",
            "health.enabled=false: advice actions are disabled",
        );
    }
    if !advice_enabled {
        return json_error(
            StatusCode::CONFLICT,
            "advice_off",
            "health.advice.mode=off: advice actions are disabled",
        );
    }
    let id = match advice::normalize_advice_key(&id) {
        Ok(id) => id,
        Err(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_id",
                "invalid advice id (expected the 32-hex dedupe_key)",
            )
        }
    };
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let note = match advice::validate_note(body.note.as_deref()) {
        Ok(note) => note,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, "invalid_note", message),
    };
    let Some(db) = state.db() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "database_unavailable",
            "database not connected",
        );
    };
    let timeout = read_timeout(&state);
    let existing = match tokio::time::timeout(
        timeout,
        ibis_search::health::get_advice(db.as_ref(), &id),
    )
    .await
    {
        Ok(Ok(existing)) => existing,
        Ok(Err(error)) => {
            tracing::warn!(
                "[HEALTH] advice read failed: {}",
                crate::health::safe_error(&error)
            );
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "database_error",
                "advice read failed",
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "database_timeout",
                "advice read timed out",
            )
        }
    };
    let Some(existing) = existing else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("advice not found: {id}"),
        );
    };
    let predicted = advice::next_status(existing.status, action);
    let outcome = (action == LifecycleAction::Apply)
        .then(|| advice::manual_outcome(&existing))
        .flatten();
    let changed = match action {
        LifecycleAction::Acknowledge => {
            tokio::time::timeout(
                timeout,
                advice::acknowledge_with_note(db.as_ref(), &id, note.as_deref()),
            )
            .await
        }
        LifecycleAction::Dismiss => {
            tokio::time::timeout(
                timeout,
                advice::dismiss_with_note(db.as_ref(), &id, note.as_deref()),
            )
            .await
        }
        LifecycleAction::Apply => {
            tokio::time::timeout(
                timeout,
                advice::apply_with_note(db.as_ref(), &id, outcome, note.as_deref()),
            )
            .await
        }
        LifecycleAction::Expire => {
            tokio::time::timeout(timeout, advice::expire(db.as_ref(), &id)).await
        }
    };
    let changed = match changed {
        Ok(Ok(changed)) => changed,
        Ok(Err(error)) => {
            tracing::warn!(
                "[HEALTH] advice transition failed: {}",
                crate::health::safe_error(&error)
            );
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "database_error",
                "advice transition failed",
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "database_timeout",
                "advice transition timed out",
            )
        }
    };
    let status = if changed {
        predicted
    } else {
        Some(existing.status)
    };
    tracing::info!(
        target: "health",
        action = lifecycle_name(action),
        advice = %id,
        changed,
        has_note = note.is_some(),
        "health_advice_lifecycle"
    );
    Json(AdviceActionResponse {
        id,
        action: lifecycle_name(action),
        changed,
        status,
        note,
    })
    .into_response()
}

// ---------------------------------------------------------------------------
// Trend (T2.2 Settings sparkline)
// ---------------------------------------------------------------------------

/// Query string for `GET /api/v1/health/trend`.
#[derive(Debug, Default, Deserialize)]
pub struct TrendParams {
    pub metric: Option<String>,
    pub days: Option<u32>,
    pub limit: Option<usize>,
    /// `raw` (default) reads the bounded `metric_sample` window; `rollup`
    /// reads the persisted daily series from `health_state.rollup` (T2.3).
    pub source: Option<String>,
}

/// One point of the bounded `metric_sample` series.
#[derive(Debug, Clone, Serialize)]
pub struct MetricPoint {
    pub at: String,
    pub value: f64,
}

/// `GET /api/v1/health/trend` payload.
#[derive(Debug, Clone, Serialize)]
pub struct TrendResponse {
    pub metric: String,
    pub unit: String,
    pub points: Vec<MetricPoint>,
    pub count: usize,
    pub warnings: Vec<String>,
}

fn empty_trend(name: &str, unit: &str, warnings: Vec<String>) -> TrendResponse {
    TrendResponse {
        metric: name.to_string(),
        unit: unit.to_string(),
        points: Vec::new(),
        count: 0,
        warnings,
    }
}

async fn trend_handler(
    State(state): State<Arc<AppState>>,
    Query(params): Query<TrendParams>,
) -> Response {
    let raw = params
        .metric
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("memory.current.count");
    let Some(name) = MetricName::parse(raw) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_metric",
            "unknown metric name",
        );
    };
    let mut warnings = Vec::new();
    let source = match params
        .source
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => "raw",
        Some(value) if value.eq_ignore_ascii_case("raw") => "raw",
        Some(value) if value.eq_ignore_ascii_case("rollup") => "rollup",
        Some(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_source",
                "unknown trend source (raw|rollup)",
            )
        }
    };
    let (enabled, _) = health_flags(&state);
    if !enabled {
        push_warning(
            &mut warnings,
            "health.enabled=false: collector and probes are disabled",
        );
        return Json(empty_trend(name.as_str(), name.unit().as_str(), warnings)).into_response();
    }
    let Some(db) = state.db() else {
        push_warning(&mut warnings, "database not connected");
        return Json(empty_trend(name.as_str(), name.unit().as_str(), warnings)).into_response();
    };
    let days = params.days.unwrap_or(7).clamp(1, 30);
    let limit = params.limit.unwrap_or(96).clamp(2, 500);
    if source == "rollup" {
        return trend_from_rollup(state, db, name, days, limit, warnings).await;
    }
    let samples = match tokio::time::timeout(
        read_timeout(&state),
        ibis_search::health::metric_series(db.as_ref(), name, days, limit),
    )
    .await
    {
        Ok(Ok(samples)) => samples,
        Ok(Err(error)) => {
            tracing::warn!(
                "[HEALTH] metric series failed: {}",
                crate::health::safe_error(&error)
            );
            push_warning(&mut warnings, "health metric series failed");
            Vec::new()
        }
        Err(_) => {
            push_warning(&mut warnings, "health metric series timed out");
            Vec::new()
        }
    };
    let points: Vec<MetricPoint> = samples
        .into_iter()
        .map(|sample| MetricPoint {
            at: sample.sampled_at,
            value: sample.value,
        })
        .collect();
    Json(TrendResponse {
        metric: name.as_str().to_string(),
        unit: name.unit().as_str().to_string(),
        count: points.len(),
        points,
        warnings,
    })
    .into_response()
}

async fn trend_from_rollup(
    state: Arc<AppState>,
    db: Arc<dyn ibis_db::executor::Executor>,
    name: MetricName,
    days: u32,
    limit: usize,
    mut warnings: Vec<String>,
) -> Response {
    let advice_state = match tokio::time::timeout(
        read_timeout(&state),
        ibis_search::health::advice_state(db.as_ref()),
    )
    .await
    {
        Ok(Ok(state)) => state,
        Ok(Err(error)) => {
            tracing::warn!(
                "[HEALTH] rollup trend read failed: {}",
                crate::health::safe_error(&error)
            );
            push_warning(&mut warnings, "health rollup trend read failed");
            return Json(empty_trend(name.as_str(), name.unit().as_str(), warnings))
                .into_response();
        }
        Err(_) => {
            push_warning(&mut warnings, "health rollup trend read timed out");
            return Json(empty_trend(name.as_str(), name.unit().as_str(), warnings))
                .into_response();
        }
    };
    let Some(rollup) = advice_state.rollup else {
        push_warning(
            &mut warnings,
            "health rollup not available (the daily rollup has not run)",
        );
        return Json(empty_trend(name.as_str(), name.unit().as_str(), warnings)).into_response();
    };
    let Some(series) = rollup.trend.get(&name) else {
        push_warning(
            &mut warnings,
            "metric is not part of the bounded rollup trend",
        );
        return Json(empty_trend(name.as_str(), name.unit().as_str(), warnings)).into_response();
    };
    let mut selected: Vec<&ibis_core::health::HealthTrendPoint> = series.iter().collect();
    if selected.len() > days as usize {
        selected = selected.split_off(selected.len() - days as usize);
    }
    if selected.len() > limit {
        selected = selected.split_off(selected.len() - limit);
    }
    let points: Vec<MetricPoint> = selected
        .into_iter()
        .map(|point| MetricPoint {
            at: point.day.clone(),
            value: point.mean,
        })
        .collect();
    Json(TrendResponse {
        metric: name.as_str().to_string(),
        unit: name.unit().as_str().to_string(),
        count: points.len(),
        points,
        warnings,
    })
    .into_response()
}

// ---------------------------------------------------------------------------
// Metrics export (T2.3)
// ---------------------------------------------------------------------------

/// Query string for `GET /api/v1/metrics`.
#[derive(Debug, Default, Deserialize)]
pub struct MetricsParams {
    /// `json` (default) or `prometheus`.
    pub format: Option<String>,
    /// Closed metric name filter.
    pub name: Option<String>,
    /// `global` or `project`.
    pub scope: Option<String>,
    /// Exact project key filter.
    pub project: Option<String>,
    /// Window: `30s`, `5m`, `1h`, `7d`, `30d` (clamped 60 s..30 d).
    pub since: Option<String>,
    /// Max rows, clamp 1..5000.
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetricsFormat {
    Json,
    Prometheus,
}

fn parse_metrics_format(raw: Option<&str>) -> Result<MetricsFormat, String> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(MetricsFormat::Json),
        Some(value) if value.eq_ignore_ascii_case("json") => Ok(MetricsFormat::Json),
        Some(value)
            if value.eq_ignore_ascii_case("prometheus") || value.eq_ignore_ascii_case("prom") =>
        {
            Ok(MetricsFormat::Prometheus)
        }
        Some(_) => Err("unknown metrics format (json|prometheus)".to_string()),
    }
}

fn parse_since(raw: Option<&str>) -> Result<u64, String> {
    let raw = raw
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("1h");
    let (number, multiplier) = match raw.chars().last() {
        Some('s') => (&raw[..raw.len() - 1], 1u64),
        Some('m') => (&raw[..raw.len() - 1], 60),
        Some('h') => (&raw[..raw.len() - 1], 3_600),
        Some('d') => (&raw[..raw.len() - 1], 86_400),
        _ => (raw, 1),
    };
    let value: u64 = number
        .parse()
        .map_err(|_| "invalid since (use 30s, 5m, 1h, 7d, 30d)".to_string())?;
    Ok(value.saturating_mul(multiplier).clamp(60, 30 * 86_400))
}

fn parse_scope_filter(raw: Option<&str>) -> Result<Option<HealthScope>, String> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(value) => HealthScope::parse(value)
            .map(Some)
            .ok_or_else(|| "unknown scope (global|project)".to_string()),
    }
}

/// `GET /api/v1/metrics` JSON payload.
#[derive(Debug, Clone, Serialize)]
pub struct MetricsResponse {
    pub generated_at: String,
    pub samples: Vec<MetricSample>,
    pub count: usize,
    pub warnings: Vec<String>,
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

async fn metrics_handler(
    State(state): State<Arc<AppState>>,
    Query(params): Query<MetricsParams>,
) -> Response {
    let format = match parse_metrics_format(params.format.as_deref()) {
        Ok(format) => format,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, "invalid_format", message),
    };
    let name = match params
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => None,
        Some(value) => match MetricName::parse(value) {
            Some(name) => Some(name),
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_metric",
                    "unknown metric name",
                )
            }
        },
    };
    let scope = match parse_scope_filter(params.scope.as_deref()) {
        Ok(scope) => scope,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, "invalid_scope", message),
    };
    let since = match parse_since(params.since.as_deref()) {
        Ok(since) => since,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, "invalid_since", message),
    };
    let limit = params.limit.unwrap_or(500).clamp(1, 5_000);
    let mut warnings = Vec::new();
    let (enabled, _) = health_flags(&state);
    if !enabled {
        push_warning(
            &mut warnings,
            "health.enabled=false: collector and probes are disabled",
        );
        return metrics_response(format, Vec::new(), warnings);
    }
    let Some(db) = state.db() else {
        push_warning(&mut warnings, "database not connected");
        return metrics_response(format, Vec::new(), warnings);
    };
    let cfg = state.config();
    let project = params
        .project
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|project| cfg.project_key(project));
    let query = MetricQuery {
        name,
        scope,
        project,
        since_secs: since,
        limit,
    };
    let samples = match tokio::time::timeout(
        read_timeout(&state),
        ibis_search::health::metric_samples(db.as_ref(), &query),
    )
    .await
    {
        Ok(Ok(samples)) => samples,
        Ok(Err(error)) => {
            tracing::warn!(
                "[HEALTH] metrics export failed: {}",
                crate::health::safe_error(&error)
            );
            push_warning(&mut warnings, "health metrics export failed");
            Vec::new()
        }
        Err(_) => {
            push_warning(&mut warnings, "health metrics export timed out");
            Vec::new()
        }
    };
    metrics_response(format, samples, warnings)
}

fn metrics_response(
    format: MetricsFormat,
    samples: Vec<MetricSample>,
    warnings: Vec<String>,
) -> Response {
    match format {
        MetricsFormat::Json => Json(MetricsResponse {
            generated_at: now_rfc3339(),
            count: samples.len(),
            samples,
            warnings,
        })
        .into_response(),
        MetricsFormat::Prometheus => (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            render_prometheus(&samples),
        )
            .into_response(),
    }
}

/// Stable Prometheus text exposition: one `# HELP`/`# TYPE` pair per metric
/// (sorted by the closed metric order), one line per latest series, labels
/// sorted and escaped. Content-free: closed names and closed label keys only.
fn render_prometheus(samples: &[MetricSample]) -> String {
    if samples.is_empty() {
        return "# no samples\n".to_string();
    }
    // The SQL returns ascending samples: the last insert per series key wins,
    // so one scrape never emits a duplicate time series.
    let mut latest: BTreeMap<(MetricName, String), &MetricSample> = BTreeMap::new();
    for sample in samples {
        latest.insert((sample.name, series_key(sample)), sample);
    }
    let mut out = String::new();
    let mut current: Option<MetricName> = None;
    for ((name, _), sample) in latest {
        if current != Some(name) {
            let prom = prom_name(name);
            out.push_str(&format!(
                "# HELP {prom} Ibis {} ({}).\n",
                name.as_str(),
                name.unit().as_str()
            ));
            out.push_str(&format!("# TYPE {prom} gauge\n"));
            current = Some(name);
        }
        out.push_str(&prom_name(name));
        out.push('{');
        let mut labels = vec![format!("scope=\"{}\"", sample.scope.as_str())];
        if let Some(project) = &sample.project {
            labels.push(format!("project=\"{}\"", prom_label_value(project)));
        }
        for (key, value) in &sample.labels {
            labels.push(format!("{}=\"{}\"", key.as_str(), prom_label_value(value)));
        }
        out.push_str(&labels.join(","));
        out.push_str("} ");
        out.push_str(&prom_value(sample.value));
        out.push('\n');
    }
    out
}

fn series_key(sample: &MetricSample) -> String {
    let mut key = String::new();
    key.push_str(sample.scope.as_str());
    key.push('\u{1f}');
    if let Some(project) = &sample.project {
        key.push_str(project);
    }
    for (label, value) in &sample.labels {
        key.push('\u{1f}');
        key.push_str(label.as_str());
        key.push('\u{1e}');
        key.push_str(value);
    }
    key
}

fn prom_name(name: MetricName) -> String {
    let mut out = String::from("ibis_");
    for ch in name.as_str().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == ':' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

fn prom_label_value(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars().take(200) {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            ch if ch.is_control() => out.push('_'),
            ch => out.push(ch),
        }
    }
    out
}

fn prom_value(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_string()
    } else if value.is_infinite() {
        if value > 0.0 {
            "+Inf".to_string()
        } else {
            "-Inf".to_string()
        }
    } else {
        format!("{value}")
    }
}

// ---------------------------------------------------------------------------
// Bounded light probe ("Run probe now", T2.2)
// ---------------------------------------------------------------------------

/// `POST /api/v1/health/probe` payload.
#[derive(Debug, Clone, Serialize)]
pub struct ProbeResponse {
    pub refreshed: bool,
    pub status: HealthStatus,
    pub generated_at: String,
    pub warnings: Vec<String>,
}

async fn probe_handler(State(state): State<Arc<AppState>>) -> Response {
    let (enabled, _) = health_flags(&state);
    if !enabled {
        return json_error(
            StatusCode::CONFLICT,
            "disabled",
            "health.enabled=false: probes are disabled and nothing was written",
        );
    }
    match collector::run_light_now(&state).await {
        Ok(snapshot) => Json(ProbeResponse {
            refreshed: true,
            status: snapshot.status,
            generated_at: snapshot.generated_at,
            warnings: snapshot.warnings,
        })
        .into_response(),
        Err(message) => json_error(StatusCode::SERVICE_UNAVAILABLE, "probe_failed", message),
    }
}

/// Whether a request may read the authenticated report: a loopback peer (the
/// mux auth middleware leaves `remote_untrusted=false`) or a request carrying
/// trusted credentials. Remote peers are always `remote_untrusted` by
/// construction (`ibis_core::auth`).
pub fn report_authorized(credentials: Option<&Credentials>) -> bool {
    credentials
        .map(|credentials| !credentials.remote_untrusted)
        .unwrap_or(false)
}

pub(crate) async fn require_trusted(req: Request, next: Next) -> Response {
    if ibis_httpserver::mux::is_auth_allowlisted(req.uri().path()) {
        return next.run(req).await;
    }
    let credentials = req.extensions().get::<Credentials>();
    if !report_authorized(credentials) {
        return (
            StatusCode::UNAUTHORIZED,
            [("content-type", "text/plain; charset=utf-8")],
            "unauthorized\n",
        )
            .into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_liveness_route_is_unauthenticated() {
        assert_eq!(
            ibis_httpserver::mux::AUTH_ALLOWLIST,
            ["/api/v1/health"],
            "the allowlist must contain exactly the cheap liveness route"
        );
        assert!(ibis_httpserver::mux::is_auth_allowlisted("/api/v1/health"));
        for path in [
            "/api/v1/health/report",
            "/api/v1/health/advice",
            "/api/v1/health/advice/0123456789abcdef0123456789abcdef/ack",
            "/api/v1/health/advice/0123456789abcdef0123456789abcdef/dismiss",
            "/api/v1/health/advice/0123456789abcdef0123456789abcdef/apply",
            "/api/v1/health/trend",
            "/api/v1/health/probe",
            "/api/v1/metrics",
            "/api/v1/activity",
            "/api/v1/activity/stream",
            "/api/v1/activity/0123456789abcdef0123456789abcdef/cancel",
            "/api/v1/topology",
            "/api/v1/topology/clients/0123456789abcdef/forget",
            "/api/v1/workspace/repos",
        ] {
            assert!(
                !ibis_httpserver::mux::is_auth_allowlisted(path),
                "{path} must stay authenticated"
            );
        }
    }

    #[test]
    fn report_requires_a_trusted_peer() {
        assert!(!report_authorized(None), "no credentials is untrusted");
        let remote = Credentials {
            remote_untrusted: true,
            ..Default::default()
        };
        assert!(!report_authorized(Some(&remote)), "remote peer rejected");
        let local = Credentials::default();
        assert!(report_authorized(Some(&local)), "loopback peer accepted");
    }

    #[test]
    fn advice_filters_parse_defaults_and_reject_unknown_values() {
        assert_eq!(parse_status_filter(None).unwrap(), Some(AdviceStatus::Open));
        assert_eq!(parse_status_filter(Some("all")).unwrap(), None);
        assert_eq!(
            parse_status_filter(Some("dismissed")).unwrap(),
            Some(AdviceStatus::Dismissed)
        );
        assert!(parse_status_filter(Some("nope")).is_err());
        assert_eq!(parse_severity_filter(None).unwrap(), None);
        assert_eq!(
            parse_severity_filter(Some("warn")).unwrap(),
            Some(Severity::Warn)
        );
        assert!(parse_severity_filter(Some("nope")).is_err());
        assert_eq!(parse_rule_filter(None).unwrap(), None);
        assert_eq!(
            parse_rule_filter(Some("review_backlog")).unwrap(),
            Some(AdviceRuleId::ReviewBacklog)
        );
        assert!(parse_rule_filter(Some("nope")).is_err());
    }

    #[test]
    fn metrics_params_parse_and_reject_invalid_values() {
        assert_eq!(parse_metrics_format(None).unwrap(), MetricsFormat::Json);
        assert_eq!(
            parse_metrics_format(Some("prometheus")).unwrap(),
            MetricsFormat::Prometheus
        );
        assert!(parse_metrics_format(Some("csv")).is_err());
        assert_eq!(parse_since(None).unwrap(), 3_600);
        assert_eq!(parse_since(Some("30s")).unwrap(), 60);
        assert_eq!(parse_since(Some("5m")).unwrap(), 300);
        assert_eq!(parse_since(Some("7d")).unwrap(), 7 * 86_400);
        assert_eq!(parse_since(Some("999d")).unwrap(), 30 * 86_400);
        assert_eq!(parse_since(Some("3600")).unwrap(), 3_600);
        assert!(parse_since(Some("nope")).is_err());
        assert_eq!(parse_scope_filter(None).unwrap(), None);
        assert_eq!(
            parse_scope_filter(Some("project")).unwrap(),
            Some(HealthScope::Project)
        );
        assert!(parse_scope_filter(Some("nope")).is_err());
    }

    fn metric_sample(
        name: MetricName,
        value: f64,
        scope: HealthScope,
        project: Option<&str>,
    ) -> MetricSample {
        let mut sample = MetricSample::new(name, value, "2026-11-30T10:00:00Z");
        sample.scope = scope;
        if let Some(project) = project {
            sample = sample.with_project(project);
        }
        sample
    }

    #[test]
    fn prometheus_exposition_is_stable_and_escapes_labels() {
        let mut sample = metric_sample(
            MetricName::MemoryCurrentCount,
            7.0,
            HealthScope::Project,
            Some("ibis-\"assistant\""),
        );
        sample
            .labels
            .insert(ibis_core::health::MetricLabelKey::Kind, "fact".to_string());
        let rendered = render_prometheus(&[sample.clone(), sample]);
        assert_eq!(
            rendered,
            "# HELP ibis_memory_current_count Ibis memory.current.count (count).\n\
             # TYPE ibis_memory_current_count gauge\n\
             ibis_memory_current_count{scope=\"project\",project=\"ibis-\\\"assistant\\\"\",kind=\"fact\"} 7\n"
        );
        assert!(!rendered.contains("query"));
        assert_eq!(render_prometheus(&[]), "# no samples\n");
    }

    #[test]
    fn prometheus_keeps_the_latest_sample_per_series() {
        let older = metric_sample(
            MetricName::RuntimeDbLatencyMs,
            10.0,
            HealthScope::Global,
            None,
        );
        let mut newer = older.clone();
        newer.value = 20.0;
        newer.sampled_at = "2026-11-30T11:00:00Z".to_string();
        let rendered = render_prometheus(&[older, newer]);
        assert!(rendered.contains("ibis_runtime_db_latency_ms{scope=\"global\"} 20\n"));
        assert!(!rendered.contains(" 10\n"));
    }

    #[test]
    fn advice_ids_are_normalized_before_use() {
        let key = "0123456789abcdef0123456789abcdef";
        assert_eq!(advice::normalize_advice_key(key).unwrap(), key);
        assert_eq!(
            advice::normalize_advice_key(&format!("health_advice:{key}")).unwrap(),
            key
        );
        assert!(advice::normalize_advice_key("short").is_err());
        assert!(advice::normalize_advice_key(&"z".repeat(32)).is_err());
    }
}
