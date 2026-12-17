//! WQ-14 T1.4 - MCP tool, resource and HTTP projections of the persisted
//! health snapshot.
//!
//! Every surface reads the latest `health_snapshot`/`health_advice` rows
//! through [`ibis_search::health`]; nothing here runs a probe. A missing DB,
//! a missing snapshot or `health.enabled=false` degrades to
//! `status=disabled` with content-free warnings, never an MCP/HTTP error.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ibis_core::health::{
    HealthAdvice, HealthAdviceMode, HealthScope, HealthSection, HealthSnapshot, HealthStatus,
    MetricName, HEALTH_SCHEMA_VERSION,
};
use ibis_db::executor::Vars;
use serde::Serialize;

use crate::args::{get_int_arg, get_string_arg};
use crate::state::AppState;
use crate::tools::{error_result, json_result, text_result, ToolResult};

use super::report;

/// Process start for the liveness `uptime_secs` (set by `main`).
static PROCESS_START: OnceLock<Instant> = OnceLock::new();

/// Records the process start once; later calls are no-ops.
pub fn mark_process_start() {
    let _ = PROCESS_START.set(Instant::now());
}

/// Process uptime in whole seconds (0 when the process start was never set).
pub fn process_uptime_secs() -> u64 {
    PROCESS_START.get_or_init(Instant::now).elapsed().as_secs()
}

/// The `system_status` section selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusSection {
    Summary,
    Memory,
    Usage,
    Efficacy,
    Storage,
    Git,
    Ai,
    Runtime,
    Advice,
    All,
}

impl StatusSection {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "summary" => Some(StatusSection::Summary),
            "memory" => Some(StatusSection::Memory),
            "usage" => Some(StatusSection::Usage),
            "efficacy" => Some(StatusSection::Efficacy),
            "storage" => Some(StatusSection::Storage),
            "git" => Some(StatusSection::Git),
            "ai" => Some(StatusSection::Ai),
            "runtime" => Some(StatusSection::Runtime),
            "advice" => Some(StatusSection::Advice),
            "all" => Some(StatusSection::All),
            _ => None,
        }
    }

    fn health_section(self) -> Option<HealthSection> {
        match self {
            StatusSection::Memory => Some(HealthSection::Memory),
            StatusSection::Usage => Some(HealthSection::Usage),
            StatusSection::Efficacy => Some(HealthSection::Efficacy),
            StatusSection::Storage => Some(HealthSection::Storage),
            StatusSection::Git => Some(HealthSection::Git),
            StatusSection::Ai => Some(HealthSection::Ai),
            StatusSection::Runtime => Some(HealthSection::Runtime),
            StatusSection::Summary | StatusSection::Advice | StatusSection::All => None,
        }
    }
}

/// The `system_status` output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFormat {
    Json,
    Text,
}

impl StatusFormat {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "json" => Some(StatusFormat::Json),
            "text" => Some(StatusFormat::Text),
            _ => None,
        }
    }
}

/// Compact summary for `section=summary`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct HealthSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_current: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_review: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_review_oldest_days: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_latency_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_db_bytes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tasks_queued: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tasks_running: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tasks_failed: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_calls: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_errors_ratio: Option<f64>,
    pub advice_open: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst_advice: Option<String>,
}

/// The filtered snapshot + advice + warnings shape shared by the tool and the
/// `ibis://health` resource.
#[derive(Debug, Clone, Serialize)]
pub struct HealthReport {
    pub status: HealthStatus,
    /// `health.enabled` (T2.2 Settings disables writes and the probe button).
    pub enabled: bool,
    /// `health.enabled && advice.mode != off` (T2.2 hides the advice list).
    pub advice_enabled: bool,
    pub generated_at: String,
    pub scope: HealthScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub version: String,
    pub role: String,
    pub uptime_secs: u64,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sections: BTreeMap<HealthSection, Vec<ibis_core::health::MetricSample>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<HealthSummary>,
    /// WQ-14 T2.3 daily rollup: day statistics, 7 d/30 d deltas and the
    /// bounded Settings trend. Additive; absent until the first rollup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollup: Option<ibis_core::health::HealthRollup>,
    pub advice: Vec<HealthAdvice>,
    pub warnings: Vec<String>,
}

impl HealthReport {
    fn disabled(state: &Arc<AppState>, project: Option<&str>, warnings: Vec<String>) -> Self {
        let cfg = state.config();
        let advice_enabled =
            cfg.health.enabled && cfg.health.advice.resolved_mode().0 != HealthAdviceMode::Off;
        HealthReport {
            status: HealthStatus::Disabled,
            enabled: cfg.health.enabled,
            advice_enabled,
            generated_at: now_rfc3339(),
            scope: if project.is_some() {
                HealthScope::Project
            } else {
                HealthScope::Global
            },
            project: project.map(str::to_string),
            version: crate::mcp_server::VERSION.to_string(),
            role: cfg.runtime.role.clone(),
            uptime_secs: process_uptime_secs(),
            sections: BTreeMap::new(),
            summary: None,
            rollup: None,
            advice: Vec::new(),
            warnings,
        }
    }
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Resolves a health project argument against the configured projects. The
/// health surfaces never echo an arbitrary tool/resource argument: an unknown
/// or unsafe name is rejected (global fallback in [`build_report`], a stable
/// error in `system_status`). Configured project keys/names are known names,
/// not free-form input.
pub(crate) fn configured_project(cfg: &ibis_core::config::Config, project: &str) -> Option<String> {
    let project = project.trim();
    if !ibis_core::health::is_safe_project_key(project) {
        return None;
    }
    for configured in &cfg.projects {
        let key = if configured.key.trim().is_empty() {
            configured.name.trim()
        } else {
            configured.key.trim()
        };
        if !ibis_core::health::is_safe_project_key(key) {
            continue;
        }
        let base = Path::new(configured.working_repo_path.trim())
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if key.eq_ignore_ascii_case(project)
            || configured.name.trim().eq_ignore_ascii_case(project)
            || base.eq_ignore_ascii_case(project)
        {
            return Some(key.to_string());
        }
    }
    None
}

fn push_warning(warnings: &mut Vec<String>, warning: &str) {
    if !warnings.iter().any(|existing| existing == warning) {
        warnings.push(warning.to_string());
    }
}

fn metric(snapshot: &HealthSnapshot, name: MetricName) -> Option<f64> {
    snapshot
        .sections
        .values()
        .flat_map(|samples| samples.iter())
        .find(|sample| sample.name == name)
        .map(|sample| sample.value)
}

fn filter_project(snapshot: &HealthSnapshot, project: &str) -> HealthSnapshot {
    if snapshot.scope == HealthScope::Project && snapshot.project.as_deref() == Some(project) {
        return snapshot.clone();
    }
    let mut filtered = snapshot.clone();
    for samples in filtered.sections.values_mut() {
        samples.retain(|sample| {
            sample
                .project
                .as_deref()
                .map(|sample_project| sample_project == project)
                .unwrap_or(true)
        });
    }
    filtered
}

/// Drops the explicit user audit note from the LLM-facing report; the
/// Settings/CLI list keeps it on the explicit user surface.
fn strip_audit_notes(advice: &mut [HealthAdvice]) {
    for item in advice {
        item.note = None;
    }
}

fn summary_of(snapshot: &HealthSnapshot, advice: &[HealthAdvice]) -> HealthSummary {
    HealthSummary {
        memory_current: metric(snapshot, MetricName::MemoryCurrentCount),
        pending_review: metric(snapshot, MetricName::MemoryPendingReviewCount),
        pending_review_oldest_days: metric(snapshot, MetricName::MemoryPendingReviewOldestDays),
        db_latency_ms: metric(snapshot, MetricName::RuntimeDbLatencyMs),
        storage_db_bytes: metric(snapshot, MetricName::StorageDbBytes),
        tasks_queued: metric(snapshot, MetricName::RuntimeTasksQueued),
        tasks_running: metric(snapshot, MetricName::RuntimeTasksRunning),
        tasks_failed: metric(snapshot, MetricName::RuntimeTasksFailed),
        ai_calls: metric(snapshot, MetricName::AiCallsCount),
        ai_errors_ratio: metric(snapshot, MetricName::AiErrorsRatio),
        advice_open: advice.len(),
        worst_advice: HealthSnapshot::worst_severity(advice)
            .map(|severity| severity.as_str().to_string()),
    }
}

fn select_sections(
    snapshot: &HealthSnapshot,
    section: StatusSection,
) -> BTreeMap<HealthSection, Vec<ibis_core::health::MetricSample>> {
    match section {
        StatusSection::All => snapshot.sections.clone(),
        StatusSection::Summary | StatusSection::Advice => BTreeMap::new(),
        specific => specific
            .health_section()
            .and_then(|section| {
                snapshot
                    .sections
                    .get(&section)
                    .map(|samples| (section, samples.clone()))
            })
            .into_iter()
            .collect(),
    }
}

/// Builds the shared report. `project` is an already-resolved project key.
pub async fn build_report(
    state: &Arc<AppState>,
    project: Option<&str>,
    section: StatusSection,
    limit: usize,
) -> HealthReport {
    let cfg = state.config();
    let enabled = cfg.health.enabled;
    let advice_enabled = enabled && cfg.health.advice.resolved_mode().0 != HealthAdviceMode::Off;
    let mut warnings = Vec::new();
    // Content-free project boundary: only a bounded project slug is echoed in
    // the report. A path/free-form resource argument falls back to the global
    // snapshot with a stable warning (never the raw value). The tool path
    // (`system_status`) additionally requires a configured project.
    let requested_project = project.map(str::trim).filter(|value| !value.is_empty());
    let project = requested_project.and_then(|value| {
        ibis_core::health::is_safe_project_key(value).then_some(value.to_string())
    });
    if requested_project.is_some() && project.is_none() {
        push_warning(&mut warnings, "invalid project: showing global health");
    }
    let project = project.as_deref();
    if !enabled {
        push_warning(
            &mut warnings,
            "health.enabled=false: collector and probes are disabled",
        );
    } else if !advice_enabled {
        push_warning(&mut warnings, "health.advice.mode=off: advice is disabled");
    }
    let Some(db) = state.db() else {
        push_warning(&mut warnings, "database not connected");
        return HealthReport::disabled(state, project, warnings);
    };
    let read_timeout = Duration::from_millis(cfg.health.query_timeout_ms.clamp(250, 10_000));
    let snapshot = match tokio::time::timeout(
        read_timeout,
        ibis_search::health::latest_snapshot(db.as_ref(), project),
    )
    .await
    {
        Ok(Ok(snapshot)) => snapshot,
        Ok(Err(error)) => {
            tracing::warn!(
                "[HEALTH] snapshot read failed: {}",
                crate::health::safe_error(&error)
            );
            push_warning(&mut warnings, "health snapshot read failed");
            None
        }
        Err(_) => {
            push_warning(&mut warnings, "health snapshot read timed out");
            None
        }
    };
    let mut advice = if advice_enabled {
        match tokio::time::timeout(
            read_timeout,
            ibis_search::health::advice(
                db.as_ref(),
                project,
                project.is_none(),
                true,
                limit.clamp(1, 50),
            ),
        )
        .await
        {
            Ok(Ok(advice)) => advice,
            Ok(Err(error)) => {
                tracing::warn!(
                    "[HEALTH] advice read failed: {}",
                    crate::health::safe_error(&error)
                );
                push_warning(&mut warnings, "health advice read failed");
                Vec::new()
            }
            Err(_) => {
                push_warning(&mut warnings, "health advice read timed out");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    // T2.2: the explicit user audit note is shown only on the Settings/CLI
    // surfaces. The LLM-facing report (`system_status`, resources, VS Code
    // report) stays content-free and never carries free-form user text.
    strip_audit_notes(&mut advice);
    // WQ-14 T2.3: the full report (`/api/v1/health/report`, `ibis://health`)
    // also carries the daily rollup so Settings can chart the bounded trend
    // and the 7 d/30 d deltas without scanning `metric_sample`. The summary
    // path skips the extra read.
    let rollup = if section == StatusSection::All {
        match tokio::time::timeout(read_timeout, ibis_search::health::advice_state(db.as_ref()))
            .await
        {
            Ok(Ok(state)) => state.rollup,
            Ok(Err(error)) => {
                tracing::warn!(
                    "[HEALTH] rollup state read failed: {}",
                    crate::health::safe_error(&error)
                );
                push_warning(&mut warnings, "health rollup state read failed");
                None
            }
            Err(_) => {
                push_warning(&mut warnings, "health rollup state read timed out");
                None
            }
        }
    } else {
        None
    };
    let Some(mut snapshot) = snapshot else {
        push_warning(
            &mut warnings,
            "no health snapshot available (collector has not run)",
        );
        let mut report = HealthReport::disabled(state, project, warnings);
        report.advice = advice;
        report.rollup = rollup;
        return report;
    };
    if let Some(project) = project {
        snapshot = filter_project(&snapshot, project);
    }
    let status = if enabled {
        snapshot.status
    } else {
        HealthStatus::Disabled
    };
    let sections = select_sections(&snapshot, section);
    let summary = (section == StatusSection::Summary).then(|| summary_of(&snapshot, &advice));
    for warning in &snapshot.warnings {
        push_warning(&mut warnings, warning);
    }
    HealthReport {
        status,
        enabled,
        advice_enabled,
        generated_at: snapshot.generated_at,
        scope: snapshot.scope,
        project: snapshot.project,
        version: snapshot.version,
        role: snapshot.role,
        uptime_secs: snapshot.uptime_secs,
        sections,
        summary,
        rollup,
        advice,
        warnings,
    }
}

/// `system_status` MCP handler. Read-only and content-free.
pub async fn system_status(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, serde_json::Value>,
) -> ToolResult {
    let project_arg = get_string_arg(args, "project_name");
    let project = if project_arg.trim().is_empty() {
        None
    } else {
        let cfg = state.config();
        match configured_project(&cfg, &state.project_key(&project_arg)) {
            Some(project) => Some(project),
            // Never echo the tool argument: a model-supplied project name is
            // not a health payload and must not round-trip into the response.
            None => return error_result("system_status: unknown project_name".to_string()),
        }
    };
    let section_arg = get_string_arg(args, "section");
    let Some(section) = StatusSection::parse(&section_arg) else {
        return error_result(
            "system_status: unknown section (summary|memory|usage|efficacy|storage|git|ai|runtime|advice|all)"
                .to_string(),
        );
    };
    let format_arg = get_string_arg(args, "format");
    let Some(format) = StatusFormat::parse(&format_arg) else {
        return error_result("system_status: unknown format (json|text)".to_string());
    };
    let limit = match get_int_arg(args, "limit") {
        Ok(value) if value > 0 => value as usize,
        Ok(_) => 5,
        Err(_) => return error_result("system_status: limit must be an integer".to_string()),
    };
    let report = build_report(state, project.as_deref(), section, limit).await;
    match format {
        StatusFormat::Json => json_result(&report),
        StatusFormat::Text => text_result(render_text(&report, section)),
    }
}

/// Compact text rendering for `format=text`.
pub fn render_text(report: &HealthReport, section: StatusSection) -> String {
    let snapshot = HealthSnapshot {
        schema_version: HEALTH_SCHEMA_VERSION,
        generated_at: report.generated_at.clone(),
        scope: report.scope,
        project: report.project.clone(),
        status: report.status,
        version: report.version.clone(),
        role: report.role.clone(),
        uptime_secs: report.uptime_secs,
        sections: report.sections.clone(),
        warnings: report.warnings.clone(),
    };
    let mut out = report::render_text(&snapshot, section.health_section());
    if let Some(summary) = &report.summary {
        out.push_str("\nSUMMARY\n");
        for (label, value) in [
            ("db_ms", summary.db_latency_ms),
            ("memory_current", summary.memory_current),
            ("pending_review", summary.pending_review),
            ("pending_oldest_days", summary.pending_review_oldest_days),
            ("storage_db_bytes", summary.storage_db_bytes),
            ("tasks_queued", summary.tasks_queued),
            ("tasks_running", summary.tasks_running),
            ("tasks_failed", summary.tasks_failed),
            ("ai_calls", summary.ai_calls),
            ("ai_errors_ratio", summary.ai_errors_ratio),
        ] {
            if let Some(value) = value {
                out.push_str(&format!("  {label} = {value}\n"));
            }
        }
        out.push_str(&format!("  advice_open = {}\n", summary.advice_open));
        if let Some(worst) = &summary.worst_advice {
            out.push_str(&format!("  worst_advice = {worst}\n"));
        }
    }
    if let Some(rollup) = &report.rollup {
        out.push_str("\nROLLUP\n");
        out.push_str(&format!("  day = {}\n", rollup.day));
        if let Some(growth) = rollup.growth_7d_ratio {
            out.push_str(&format!("  storage_growth_7d = {growth:.4}\n"));
        }
        if let Some(growth) = rollup.growth_30d_ratio {
            out.push_str(&format!("  storage_growth_30d = {growth:.4}\n"));
        }
        for (name, delta) in rollup.deltas.iter().take(12) {
            out.push_str(&format!(
                "  {} = {:.2} (7d {:+.2}, 30d {:+.2})\n",
                name.as_str(),
                delta.current,
                delta.delta_7d,
                delta.delta_30d
            ));
        }
    }
    if !report.advice.is_empty() {
        out.push_str("\nADVICE\n");
        for advice in &report.advice {
            out.push_str(&format!(
                "  [{}] {}: {}",
                advice.severity.as_str(),
                advice.rule.as_str(),
                advice.message
            ));
            if let Some(action) = &advice.action {
                out.push_str(&format!(" -> {}", action_label(action)));
            }
            out.push('\n');
        }
    }
    out
}

fn action_label(action: &ibis_core::health::HealthAction) -> String {
    let mut label = action
        .tool
        .clone()
        .or_else(|| action.command.clone())
        .unwrap_or_else(|| action.kind.as_str().to_string());
    if !action.args.is_empty() {
        label.push('(');
        label.push_str(
            &action
                .args
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        label.push(')');
    }
    label
}

/// Cheap liveness payload for `GET /api/v1/health` (no counts).
#[derive(Debug, Clone, Serialize)]
pub struct Liveness {
    pub status: HealthStatus,
    pub checks: LivenessChecks,
    pub version: String,
    pub uptime_secs: u64,
}

/// The three liveness checks (booleans only).
#[derive(Debug, Clone, Copy, Serialize)]
pub struct LivenessChecks {
    pub db: bool,
    pub sidecar: bool,
    pub ai: bool,
}

/// Builds the liveness payload. The DB check is one bounded `RETURN 1`; the
/// sidecar/AI checks are process-local. No counts, no project data.
pub async fn liveness(state: &Arc<AppState>) -> Liveness {
    let cfg = state.config();
    let db = state.db();
    let db_ok = match db.as_ref() {
        Some(db) => tokio::time::timeout(
            Duration::from_millis(250),
            db.smart_query("RETURN 1;", Vars::new()),
        )
        .await
        .map(|result| result.is_ok())
        .unwrap_or(false),
        None => false,
    };
    let snapshot = match db.as_ref() {
        Some(db) => tokio::time::timeout(
            Duration::from_millis(250),
            ibis_search::health::latest_snapshot(db.as_ref(), None),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .flatten(),
        None => None,
    };
    let sidecar = snapshot
        .as_ref()
        .and_then(|snapshot| metric(snapshot, MetricName::RuntimeSidecarUp))
        .map(|value| value > 0.0)
        .unwrap_or(db_ok);
    let ai = {
        let client = state.ai();
        client.is_functional() || client.is_embedding_functional()
    };
    let status = if !cfg.health.enabled {
        HealthStatus::Disabled
    } else if !db_ok {
        HealthStatus::Error
    } else {
        snapshot
            .as_ref()
            .map(|snapshot| snapshot.status)
            .unwrap_or(HealthStatus::Ok)
    };
    Liveness {
        status,
        checks: LivenessChecks {
            db: db_ok,
            sidecar,
            ai,
        },
        version: crate::mcp_server::VERSION.to_string(),
        uptime_secs: process_uptime_secs(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibis_core::health::Severity;

    #[test]
    fn section_and_format_parse_defaults() {
        assert_eq!(StatusSection::parse(""), Some(StatusSection::Summary));
        assert_eq!(StatusSection::parse("MEMORY"), Some(StatusSection::Memory));
        assert_eq!(StatusSection::parse("all"), Some(StatusSection::All));
        assert_eq!(StatusSection::parse("nope"), None);
        assert_eq!(StatusFormat::parse(""), Some(StatusFormat::Json));
        assert_eq!(StatusFormat::parse("TEXT"), Some(StatusFormat::Text));
        assert_eq!(StatusFormat::parse("yaml"), None);
    }

    #[test]
    fn audit_notes_are_stripped_from_the_llm_report() {
        let mut advice = vec![HealthAdvice::new(
            ibis_core::health::AdviceRuleId::ReviewBacklog,
            Severity::Warn,
            HealthScope::Global,
            None,
            "k",
            "message",
        )];
        advice[0].note = Some("checked by ops".to_string());
        strip_audit_notes(&mut advice);
        assert!(advice[0].note.is_none());
    }

    #[test]
    fn project_filter_keeps_unscoped_and_matching_samples() {
        use ibis_core::health::{MetricSample, Severity};
        let mut snapshot = HealthSnapshot::new(
            HealthScope::Global,
            None,
            HealthStatus::Degraded,
            "0.3.0",
            "all",
            1,
        );
        snapshot.push(
            HealthSection::Memory,
            MetricSample::new(MetricName::MemoryCurrentCount, 1.0, "2026-11-30T10:00:00Z")
                .with_project("ibis"),
        );
        snapshot.push(
            HealthSection::Memory,
            MetricSample::new(MetricName::MemoryNew30d, 2.0, "2026-11-30T10:00:00Z")
                .with_project("other"),
        );
        snapshot.push(
            HealthSection::Storage,
            MetricSample::new(MetricName::StorageDbBytes, 3.0, "2026-11-30T10:00:00Z"),
        );
        let filtered = filter_project(&snapshot, "ibis");
        assert_eq!(filtered.section(HealthSection::Memory).len(), 1);
        assert_eq!(
            filtered.section(HealthSection::Memory)[0].name,
            MetricName::MemoryCurrentCount
        );
        assert_eq!(filtered.section(HealthSection::Storage).len(), 1);
        let advice = vec![HealthAdvice::new(
            ibis_core::health::AdviceRuleId::ReviewBacklog,
            Severity::Warn,
            HealthScope::Global,
            None,
            "k",
            "message",
        )];
        assert_eq!(
            summary_of(&snapshot, &advice).worst_advice.as_deref(),
            Some("warn")
        );
    }
}
