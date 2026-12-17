//! WQ-14 T1.3 - `health` duty collector.
//!
//! The collector runs only when the `health` duty is enabled and (with leases)
//! this process holds the lease. It writes `health_snapshot` + `metric_sample`
//! rows, updates `system:health`, and prunes expired series on the rollup
//! cadence. Every write is fail-open: a DB error is a warning, never a crash.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ibis_core::config::Config;
use ibis_core::health::{
    HealthAdviceMode, HealthSection, HealthSnapshot, MetricLabelKey, MetricName, MetricSample,
};
use ibis_db::executor::{Executor, Vars};
use ibis_db::value::{Object, Value};
use tokio_util::sync::CancellationToken;

use crate::state::AppState;

use super::advice;
use super::probe::{self, ProbeTarget};
use super::rollup;

/// Daily rollup budget: the job reads one 24 h window, 30 d baselines and the
/// applied advice, then writes one transaction. It is off the request path;
/// the budget only prevents a hung query from stalling the collector.
const ROLLUP_BUDGET: Duration = Duration::from_secs(120);

/// Starts the collector task. Returns `None` when `health.enabled=false`.
/// The caller passes the `health` duty token, so a lost lease stops the loop.
pub fn start(
    state: &Arc<AppState>,
    token: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    let cfg = state.config();
    if !cfg.health.enabled {
        tracing::debug!("[HEALTH] health.enabled=false: collector not started");
        return None;
    }
    let target = ProbeTarget::from_config(&cfg);
    let state = state.clone();
    Some(tokio::spawn(async move {
        run(state, cfg, target, token).await;
    }))
}

/// T2.2 "Run probe now": one bounded **light** probe + snapshot refresh on
/// the request path. It never runs the full probe, the advice evaluator or the
/// `auto_safe` executor; it reads project data and writes only
/// `health_snapshot`/`metric_sample` (plus the light cadence stamp).
/// `health.enabled=false` and a missing DB are errors and write nothing.
pub async fn run_light_now(state: &Arc<AppState>) -> Result<HealthSnapshot, String> {
    let cfg = state.config();
    if !cfg.health.enabled {
        return Err("health.enabled=false: collector and probes are disabled".to_string());
    }
    let Some(db) = state.db() else {
        return Err("database not connected".to_string());
    };
    let target = ProbeTarget::from_config(&cfg);
    // Light budget: the configured probe timeout, capped at 2 s so a settings
    // click cannot hang a request; the collector keeps its own cadence.
    let budget = Duration::from_millis(cfg.health.query_timeout_ms.clamp(500, 2_000));
    let snapshot = tokio::time::timeout(
        budget,
        probe::collect_light(&cfg, &target, Some(db.as_ref())),
    )
    .await
    .map_err(|_| "health probe timed out".to_string())?;
    tokio::time::timeout(budget, persist_snapshot(db.as_ref(), &snapshot, false))
        .await
        .map_err(|_| "health snapshot persist timed out".to_string())?
        .map_err(|error| {
            tracing::warn!(
                "[HEALTH] probe persist failed: {}",
                crate::health::safe_error(&error)
            );
            "health snapshot persist failed".to_string()
        })?;
    Ok(snapshot)
}

async fn run(
    state: Arc<AppState>,
    cfg: Arc<Config>,
    target: ProbeTarget,
    token: CancellationToken,
) {
    let light = Duration::from_secs(cfg.health.light_secs.max(1));
    let full = Duration::from_secs(cfg.health.full_secs.max(1));
    let rollup_every = Duration::from_secs(cfg.health.rollup_secs.max(1));
    let mut ticker = tokio::time::interval(light);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_full: Option<Instant> = None;
    let mut last_rollup = Instant::now();
    let mut notifier = crate::health::notify::HealthNotifier::default();
    // WQ-14 T2.1: one executor per collector lifetime (attempt cooldown state)
    // and the production incremental-ingest sink (the existing manager queue).
    let auto_safe = crate::health::actions::AutoSafeExecutor::default();
    let ingest_sink = crate::health::actions::StateIngestSink::new(state.clone());
    tracing::info!(
        "[HEALTH] collector started: light={}s full={}s rollup={}s",
        light.as_secs(),
        full.as_secs(),
        rollup_every.as_secs()
    );

    loop {
        tokio::select! {
            _ = token.cancelled() => break,
            _ = ticker.tick() => {
                let full_due = last_full
                    .map(|at| at.elapsed() >= full)
                    .unwrap_or(true);
                let Some(db) = state.db() else {
                    tracing::debug!("[HEALTH] database not connected; snapshot skipped");
                    continue;
                };
                let snapshot = if full_due {
                    last_full = Some(Instant::now());
                    probe::collect_snapshot(&cfg, &target, None, Some(db.as_ref())).await
                } else {
                    probe::collect_light(&cfg, &target, Some(db.as_ref())).await
                };
                let mut snapshot = snapshot;
                if full_due {
                    if let Err(error) =
                        advice::append_growth_delta(db.as_ref(), &mut snapshot).await
                    {
                        tracing::warn!("[HEALTH] growth delta failed: {}", crate::health::safe_error(&error));
                    }
                }
                let l0 = ibis_ai::Metrics::global().snapshot();
                append_l0_metrics(&mut snapshot, &l0);
                if let Err(error) = persist_snapshot(db.as_ref(), &snapshot, full_due).await {
                    tracing::warn!("[HEALTH] snapshot persist failed: {}", crate::health::safe_error(&error));
                } else {
                    // Only reset after a committed transaction; a failed
                    // persist keeps the counters for the next tick.
                    ibis_ai::Metrics::global().flush();
                    // WQ-14 T1.5/T2.1: read the live config so a settings
                    // change to `mode`/`dry_run`/`enabled` takes effect on the
                    // next tick, not only after a restart. The probe cadence
                    // remains the start snapshot (T1.3).
                    let live_cfg = state.config();
                    let (live_mode, _) = live_cfg.health.advice.resolved_mode();
                    // WQ-14 T1.5: evaluate the advice rules on the committed
                    // snapshot. `mode=off`/`enabled=false` are no-ops; the
                    // T2.1 executor runs immediately after this block.
                    if live_mode != HealthAdviceMode::Off {
                        match advice::evaluate_and_persist(
                            db.as_ref(),
                            &live_cfg.health,
                            &snapshot,
                        )
                        .await
                        {
                            Ok(outcome) => {
                                if !outcome.created.is_empty()
                                    || !outcome.updated.is_empty()
                                    || !outcome.expired.is_empty()
                                {
                                    tracing::debug!(
                                        "[HEALTH] advice created={} updated={} expired={} dry_run={}",
                                        outcome.created.len(),
                                        outcome.updated.len(),
                                        outcome.expired.len(),
                                        outcome.dry_run
                                    );
                                }
                            }
                            Err(error) => {
                                tracing::warn!("[HEALTH] advice evaluation failed: {}", crate::health::safe_error(&error));
                            }
                        }
                    }
                    // WQ-14 T2.1: execute the auto_safe whitelist after the
                    // advice evaluation, before the resource notification so a
                    // lifecycle change (open -> applied) is visible to the
                    // notifier in the same tick. Bounded, fail-open and never
                    // on the request path.
                    if live_mode == HealthAdviceMode::AutoSafe {
                        let actions = auto_safe
                            .run_once(db.as_ref(), &live_cfg, Some(&ingest_sink))
                            .await;
                        if !actions.reports.is_empty() {
                            tracing::debug!(
                                "[HEALTH] auto_safe reports={} dry_run={}",
                                actions.reports.len(),
                                actions.dry_run
                            );
                        }
                    }
                    // WQ-14 T1.4/T1.5: sparse resource updates on a new
                    // warn/error advice, a status change or an advice
                    // lifecycle change (1/60 s per scope, coalesced).
                    if live_cfg.health.notify.resource {
                        crate::health::notify::publish(
                            &state.resource_subs,
                            db.as_ref(),
                            snapshot.status,
                            &mut notifier,
                        )
                        .await;
                    }
                }
                if last_rollup.elapsed() >= rollup_every {
                    last_rollup = Instant::now();
                    // WQ-14 T2.3: one bounded daily rollup (deltas, retention,
                    // day statistics, advice outcomes/confidence). The budget
                    // is generous for the daily job but keeps a hung query
                    // from stalling the collector forever.
                    match tokio::time::timeout(
                        ROLLUP_BUDGET,
                        rollup::run(db.as_ref(), &cfg, chrono::Utc::now()),
                    )
                    .await
                    {
                        Ok(Ok(outcome)) => {
                            tracing::info!(
                                target: "health",
                                day = %outcome.day,
                                metrics = outcome.metric_count,
                                deltas = outcome.delta_count,
                                outcomes = outcome.outcome_count,
                                confidence_updates = outcome.confidence_updates,
                                degraded_rules = outcome.degraded_rules.len(),
                                warnings = outcome.warnings.len(),
                                "health_rollup"
                            );
                        }
                        Ok(Err(error)) => tracing::warn!(
                            "[HEALTH] rollup failed: {}",
                            crate::health::safe_error(&error)
                        ),
                        Err(_) => tracing::warn!("[HEALTH] rollup timed out"),
                    }
                }
            }
        }
    }
    tracing::debug!("[HEALTH] collector stopped");
}

/// Maps the L0 counters into `usage.*` / `ai.*` samples. Content-free: tool
/// names are the closed registry ids, no arguments or outputs.
fn append_l0_metrics(snapshot: &mut HealthSnapshot, l0: &ibis_ai::MetricsSnapshot) {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    macro_rules! push {
        ($name:expr, $value:expr) => {
            snapshot.push(
                HealthSection::Usage,
                MetricSample::new($name, $value, now.clone()),
            )
        };
    }
    push!(MetricName::UsageToolCallsCount, l0.tool_calls as f64);
    if l0.tool_calls > 0 {
        push!(
            MetricName::UsageToolErrorsRatio,
            l0.tool_errors as f64 / l0.tool_calls as f64
        );
    }
    for (tool, counter) in &l0.tools {
        let mut sample = MetricSample::new(
            MetricName::UsageToolLatencyP95Ms,
            counter.latency_p95_ms,
            now.clone(),
        );
        sample.labels.insert(MetricLabelKey::Tool, tool.clone());
        snapshot.push(HealthSection::Usage, sample);
    }
    push!(MetricName::UsageSearchCount, l0.search_calls as f64);
    if l0.search_calls > 0 {
        push!(
            MetricName::UsageSearchZeroResultRatio,
            l0.search_zero_results as f64 / l0.search_calls as f64
        );
        push!(
            MetricName::UsageRecallHitsPerSearch,
            l0.recall_hits as f64 / l0.search_calls as f64
        );
    }
    push!(MetricName::UsageExpandCount, l0.expand_calls as f64);
    push!(MetricName::AiCallsCount, l0.ai_calls as f64);
    if l0.ai_calls > 0 {
        push!(
            MetricName::AiErrorsRatio,
            l0.ai_errors as f64 / l0.ai_calls as f64
        );
    }
    push!(MetricName::AiFallbackCount, l0.ai_fallbacks as f64);
    push!(MetricName::AiLatencyP50Ms, l0.ai_latency_p50_ms);
    push!(MetricName::AiLatencyP95Ms, l0.ai_latency_p95_ms);
    push!(MetricName::AiTokensCount, l0.ai_tokens as f64);
}

/// Persists one snapshot and its metric samples. `full` also stamps
/// `system:health.last_full_at`.
pub async fn persist_snapshot(
    db: &dyn Executor,
    snapshot: &HealthSnapshot,
    full: bool,
) -> Result<(), String> {
    // Content-free write boundary: a probe (or a caller-built snapshot) may
    // carry a legacy label/warning; the stored payload and every metric row
    // must stay closed. The clone is cheap relative to the DB write.
    let mut snapshot = snapshot.clone();
    snapshot.sanitize();
    let snapshot = &snapshot;
    let mut vars = Vars::new();
    let mut sql = String::from("BEGIN TRANSACTION;\n");
    sql.push_str(
        "CREATE health_snapshot SET schema_version = $schema_version, \
         generated_at = time::now(), scope = $scope, project = $project, \
         status = $status, version = $version, role = $role, \
         uptime_secs = $uptime_secs, payload = $payload, warnings = $warnings;\n",
    );
    vars.insert(
        "schema_version".to_string(),
        Value::from_t(snapshot.schema_version as i64),
    );
    vars.insert("scope".to_string(), Value::from_t(snapshot.scope.as_str()));
    vars.insert(
        "project".to_string(),
        snapshot
            .project
            .as_deref()
            .map(Value::from_t)
            .unwrap_or(Value::None),
    );
    vars.insert(
        "status".to_string(),
        Value::from_t(snapshot.status.as_str()),
    );
    vars.insert(
        "version".to_string(),
        Value::from_t(snapshot.version.as_str()),
    );
    vars.insert("role".to_string(), Value::from_t(snapshot.role.as_str()));
    vars.insert(
        "uptime_secs".to_string(),
        Value::from_t(snapshot.uptime_secs as i64),
    );
    vars.insert("payload".to_string(), snapshot_value(snapshot));
    let warnings = snapshot
        .warnings
        .iter()
        .map(|warning| Value::from_t(warning.as_str()))
        .collect::<Vec<_>>();
    vars.insert("warnings".to_string(), Value::Array(warnings.into()));

    for (index, sample) in snapshot.sections.values().flatten().enumerate() {
        append_metric_statement(&mut sql, &mut vars, index, sample);
    }

    let stamp = if full {
        "UPSERT system:health SET last_light_at = time::now(), last_full_at = time::now();\n"
    } else {
        "UPSERT system:health SET last_light_at = time::now();\n"
    };
    sql.push_str(stamp);
    sql.push_str("COMMIT TRANSACTION;\n");
    db.smart_query(&sql, vars)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn append_metric_statement(sql: &mut String, vars: &mut Vars, index: usize, sample: &MetricSample) {
    sql.push_str(&format!(
        "CREATE metric_sample SET name = $n{index}, value = $v{index}, \
         unit = $u{index}, scope = $s{index}, project = $p{index}, \
         labels = $l{index}, sampled_at = time::now();\n"
    ));
    vars.insert(format!("n{index}"), Value::from_t(sample.name.as_str()));
    vars.insert(format!("v{index}"), Value::from_t(sample.value));
    vars.insert(format!("u{index}"), Value::from_t(sample.unit.as_str()));
    vars.insert(format!("s{index}"), Value::from_t(sample.scope.as_str()));
    vars.insert(
        format!("p{index}"),
        sample
            .project
            .as_deref()
            .map(Value::from_t)
            .unwrap_or(Value::None),
    );
    if sample.labels.is_empty() {
        vars.insert(format!("l{index}"), Value::None);
    } else {
        let mut labels = Object::new();
        for (key, value) in &sample.labels {
            labels.insert(key.as_str(), Value::from_t(value.as_str()));
        }
        vars.insert(format!("l{index}"), Value::Object(labels));
    }
}

/// Content-free payload: closed section keys, closed metric names, numeric
/// values and closed label keys. No query text, memory content or path.
fn snapshot_value(snapshot: &HealthSnapshot) -> Value {
    let mut payload = Object::new();
    payload.insert(
        "schema_version",
        Value::from_t(snapshot.schema_version as i64),
    );
    payload.insert(
        "generated_at",
        Value::from_t(snapshot.generated_at.as_str()),
    );
    payload.insert("scope", Value::from_t(snapshot.scope.as_str()));
    if let Some(project) = &snapshot.project {
        payload.insert("project", Value::from_t(project.as_str()));
    }
    payload.insert("status", Value::from_t(snapshot.status.as_str()));
    payload.insert("version", Value::from_t(snapshot.version.as_str()));
    payload.insert("role", Value::from_t(snapshot.role.as_str()));
    payload.insert("uptime_secs", Value::from_t(snapshot.uptime_secs as i64));

    let mut sections = Object::new();
    for (section, samples) in &snapshot.sections {
        let mut array = Vec::new();
        for sample in samples {
            let mut row = Object::new();
            row.insert("name", Value::from_t(sample.name.as_str()));
            row.insert("value", Value::from_t(sample.value));
            row.insert("unit", Value::from_t(sample.unit.as_str()));
            row.insert("scope", Value::from_t(sample.scope.as_str()));
            if let Some(project) = &sample.project {
                row.insert("project", Value::from_t(project.as_str()));
            }
            if !sample.labels.is_empty() {
                let mut labels = Object::new();
                for (key, value) in &sample.labels {
                    labels.insert(key.as_str(), Value::from_t(value.as_str()));
                }
                row.insert("labels", Value::Object(labels));
            }
            row.insert("sampled_at", Value::from_t(sample.sampled_at.as_str()));
            array.push(Value::Object(row));
        }
        sections.insert(section.as_str(), Value::Array(array.into()));
    }
    payload.insert("sections", Value::Object(sections));
    let warnings = snapshot
        .warnings
        .iter()
        .map(|warning| Value::from_t(warning.as_str()))
        .collect::<Vec<_>>();
    payload.insert("warnings", Value::Array(warnings.into()));
    Value::Object(payload)
}

/// Rollup wrapper kept for the T1.3 live suite: runs the T2.3 rollup at
/// `Utc::now()` and discards the summary.
pub async fn rollup(db: &dyn Executor, cfg: &Config) -> Result<(), String> {
    rollup::run(db, cfg, chrono::Utc::now()).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibis_core::health::{HealthScope, HealthStatus, MetricName};

    #[test]
    fn l0_metrics_map_to_usage_samples() {
        let l0 = ibis_ai::MetricsSnapshot {
            tool_calls: 4,
            tool_errors: 1,
            tools: [(
                "memory_search".to_string(),
                ibis_ai::ToolCounter {
                    calls: 4,
                    errors: 1,
                    latency_p50_ms: 2.0,
                    latency_p95_ms: 8.0,
                },
            )]
            .into_iter()
            .collect(),
            ai_calls: 2,
            ai_errors: 0,
            ai_tokens: 42,
            ai_fallbacks: 0,
            ai_latency_p50_ms: 10.0,
            ai_latency_p95_ms: 20.0,
            ai_providers: Default::default(),
            search_calls: 3,
            search_zero_results: 1,
            recall_hits: 7,
            expand_calls: 2,
        };
        let mut snapshot = HealthSnapshot::new(
            HealthScope::Global,
            None,
            HealthStatus::Ok,
            "0.3.0",
            "all",
            1,
        );
        append_l0_metrics(&mut snapshot, &l0);
        let usage = snapshot.section(HealthSection::Usage);
        assert!(usage
            .iter()
            .any(|sample| sample.name == MetricName::UsageToolCallsCount && sample.value == 4.0));
        assert!(usage.iter().any(|sample| {
            sample.name == MetricName::UsageToolErrorsRatio && (sample.value - 0.25).abs() < 1e-9
        }));
        assert!(usage.iter().any(|sample| {
            sample.name == MetricName::UsageToolLatencyP95Ms
                && sample.labels.get(&MetricLabelKey::Tool).map(String::as_str)
                    == Some("memory_search")
        }));
        assert!(usage.iter().any(|sample| {
            sample.name == MetricName::UsageSearchZeroResultRatio
                && (sample.value - 1.0 / 3.0).abs() < 1e-9
        }));
        assert!(usage
            .iter()
            .any(|sample| { sample.name == MetricName::AiTokensCount && sample.value == 42.0 }));
        assert!(usage
            .iter()
            .any(|sample| sample.name == MetricName::AiLatencyP95Ms && sample.value == 20.0));
    }

    #[test]
    fn snapshot_payload_has_only_closed_metric_fields() {
        let mut snapshot = HealthSnapshot::new(
            HealthScope::Global,
            None,
            HealthStatus::Ok,
            "0.3.0",
            "all",
            1,
        );
        snapshot.push(
            ibis_core::health::HealthSection::Memory,
            MetricSample::new(MetricName::MemoryCurrentCount, 3.0, "2026-11-29T10:00:00Z")
                .with_project("ibis"),
        );
        snapshot.warn("db latency high");
        let value = snapshot_value(&snapshot);
        let rendered = format!("{value:?}");
        assert!(rendered.contains("memory.current.count"));
        assert!(rendered.contains("sections"));
        assert!(!rendered.contains("query"));
        assert!(!rendered.contains("content"));
    }
}
