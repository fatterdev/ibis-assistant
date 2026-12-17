//! WQ-14 T1.4 - read-only health snapshot/advice surfaces.
//!
//! The collector writes `health_snapshot` (one `payload` object per tick) and
//! `health_advice` rows; the MCP tool, the `ibis://health` resource, the
//! session-start block and the HTTP report all read the latest persisted rows
//! from here. No probe runs on this path and every query is a `SELECT`.
//!
//! Content-free by construction: the snapshot payload is the closed
//! [`HealthSnapshot`] contract and advice rows carry rule ids, closed metric
//! names, enum labels and messages written by the advice engine. Raw driver
//! values are decoded through [`ibis_db::value::Value::into_json_value`] into
//! the typed contract, never hand-digged.

use std::collections::BTreeMap;

use ibis_core::health::{
    AdviceRuleId, AdviceStatus, HealthAction, HealthAdvice, HealthAdviceState, HealthOutcome,
    HealthScope, HealthSnapshot, MetricLabelKey, MetricName, MetricSample, Severity,
};
use ibis_db::executor::{Executor, Vars};
use ibis_db::value::Value as DbValue;
use serde::de::DeserializeOwned;

use crate::memory::{bind, Bindings};
use crate::rows;

/// URI of the global health resource.
pub const HEALTH_URI: &str = "ibis://health";

/// URI of one project health resource.
pub fn project_uri(project: &str) -> String {
    format!("{HEALTH_URI}/{project}")
}

/// Reads the latest project snapshot when `project` is set, falling back to
/// the latest global snapshot. `Ok(None)` means the collector has not written
/// a snapshot yet (or the row has an undecodable payload).
pub async fn latest_snapshot(
    db: &dyn Executor,
    project: Option<&str>,
) -> Result<Option<HealthSnapshot>, String> {
    if let Some(project) = project.map(str::trim).filter(|value| !value.is_empty()) {
        if let Some(snapshot) = snapshot_row(db, Some(project)).await? {
            return Ok(Some(snapshot));
        }
    }
    snapshot_row(db, None).await
}

async fn snapshot_row(
    db: &dyn Executor,
    project: Option<&str>,
) -> Result<Option<HealthSnapshot>, String> {
    let (sql, vars): (&str, Vars) = match project {
        Some(project) => (
            "SELECT payload FROM health_snapshot WHERE scope = 'project' AND project = $project \
             ORDER BY generated_at DESC LIMIT 1;",
            bind(vec![("project".to_string(), DbValue::from_t(project))]),
        ),
        None => (
            "SELECT payload FROM health_snapshot WHERE scope = 'global' \
             ORDER BY generated_at DESC LIMIT 1;",
            Vars::new(),
        ),
    };
    let outcome = db
        .smart_query(sql, vars)
        .await
        .map_err(|error| format!("read health_snapshot: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    let Some(row) = rows::object_rows(&rows).into_iter().next() else {
        return Ok(None);
    };
    let payload = rows::field(row, "payload");
    if matches!(payload, DbValue::None | DbValue::Null) {
        return Ok(None);
    }
    let json = payload.clone().into_json_value();
    serde_json::from_value(json)
        .map(|mut snapshot: HealthSnapshot| {
            snapshot.sanitize();
            Some(snapshot)
        })
        .map_err(|error| format!("decode health_snapshot payload: {error}"))
}

/// Reads open/acknowledged advice for a scope.
///
/// - `project = Some(p)` selects the project's rows; `include_global` also
///   keeps global rows (session-start wants both).
/// - `include_info = false` keeps only `warn`/`error` (session-start and
///   resource notifications).
/// - Rows are sorted by severity (error > warn > info) then newest first.
pub async fn advice(
    db: &dyn Executor,
    project: Option<&str>,
    include_global: bool,
    include_info: bool,
    limit: usize,
) -> Result<Vec<HealthAdvice>, String> {
    let limit = limit.clamp(1, 200);
    let mut where_parts = vec!["status IN ['open', 'acknowledged']".to_string()];
    if !include_info {
        where_parts.push("severity IN ['warn', 'error']".to_string());
    }
    let mut vars = Bindings::new();
    match project.map(str::trim).filter(|value| !value.is_empty()) {
        Some(project) if include_global => {
            where_parts.push(
                "(scope = 'global' OR (scope = 'project' AND project = $project))".to_string(),
            );
            vars.push(("project".to_string(), DbValue::from_t(project)));
        }
        Some(project) => {
            where_parts.push("scope = 'project' AND project = $project".to_string());
            vars.push(("project".to_string(), DbValue::from_t(project)));
        }
        None => where_parts.push("scope = 'global'".to_string()),
    }
    let sql = format!(
        "SELECT rule, severity, status, scope, project, dedupe_key, evidence, message, \
         action, outcome, created_at, updated_at, applied_at, expires_at, note \
         FROM health_advice WHERE {} ORDER BY created_at DESC LIMIT $limit;",
        where_parts.join(" AND ")
    );
    vars.push(("limit".to_string(), DbValue::from_t(limit as i64)));
    let outcome = db
        .smart_query(&sql, bind(vars))
        .await
        .map_err(|error| format!("read health_advice: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    let mut advice: Vec<HealthAdvice> = rows::object_rows(&rows)
        .into_iter()
        .filter_map(advice_from_row)
        .collect();
    if !include_info {
        advice.retain(|item| item.severity != Severity::Info);
    }
    advice.sort_by(|a, b| {
        b.severity
            .rank()
            .cmp(&a.severity.rank())
            .then_with(|| b.created_at.cmp(&a.created_at))
    });
    advice.truncate(limit);
    Ok(advice)
}

/// Reads every open/acknowledged advice row regardless of scope (the
/// collector's notification diff). Bounded by `limit`.
pub async fn all_advice(
    db: &dyn Executor,
    include_info: bool,
    limit: usize,
) -> Result<Vec<HealthAdvice>, String> {
    let limit = limit.clamp(1, 500);
    let mut sql = String::from(
        "SELECT rule, severity, status, scope, project, dedupe_key, evidence, message, \
         action, outcome, created_at, updated_at, applied_at, expires_at, note \
         FROM health_advice WHERE status IN ['open', 'acknowledged']",
    );
    if !include_info {
        sql.push_str(" AND severity IN ['warn', 'error']");
    }
    sql.push_str(" ORDER BY created_at DESC LIMIT $limit;");
    let vars = bind(vec![("limit".to_string(), DbValue::from_t(limit as i64))]);
    let outcome = db
        .smart_query(&sql, vars)
        .await
        .map_err(|error| format!("read health_advice: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&rows)
        .into_iter()
        .filter_map(advice_from_row)
        .filter(|item| include_info || item.severity != Severity::Info)
        .collect())
}

/// Reads every advice row updated within `days`, regardless of status. The
/// advice engine uses it to find the current and previous buckets, terminal
/// rows (do not resurrect a dismissed bucket) and the rolling-24h budget.
pub async fn recent_advice(
    db: &dyn Executor,
    days: u32,
    limit: usize,
) -> Result<Vec<HealthAdvice>, String> {
    let days = days.clamp(1, 30);
    let limit = limit.clamp(1, 500);
    let sql = format!(
        "SELECT rule, severity, status, scope, project, dedupe_key, evidence, message, \
         action, outcome, created_at, updated_at, applied_at, expires_at, note \
         FROM health_advice WHERE updated_at > time::now() - {days}d \
         ORDER BY updated_at DESC LIMIT $limit;"
    );
    let vars = bind(vec![("limit".to_string(), DbValue::from_t(limit as i64))]);
    let outcome = db
        .smart_query(&sql, vars)
        .await
        .map_err(|error| format!("read recent health_advice: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&rows)
        .into_iter()
        .filter_map(advice_from_row)
        .collect())
}

/// Filters for the T2.2 advice list (CLI/Settings). `None` means "any".
#[derive(Debug, Clone, Default)]
pub struct AdviceQuery {
    pub status: Option<AdviceStatus>,
    pub severity: Option<Severity>,
    pub rule: Option<AdviceRuleId>,
    /// Already-normalized project key. `None` means every scope.
    pub project: Option<String>,
    /// When `project` is set, also keep global rows (they apply to it).
    pub include_global: bool,
    pub limit: usize,
}

/// Reads advice rows with the T2.2 filters. Unlike [`advice`] this can return
/// terminal rows (`dismissed`/`applied`/`expired`) when the caller asks for
/// them, so the CLI can audit the lifecycle.
pub async fn list_advice(
    db: &dyn Executor,
    query: &AdviceQuery,
) -> Result<Vec<HealthAdvice>, String> {
    let limit = query.limit.clamp(1, 200);
    let mut where_parts = Vec::new();
    let mut vars = Bindings::new();
    if let Some(status) = query.status {
        where_parts.push("status = $status".to_string());
        vars.push(("status".to_string(), DbValue::from_t(status.as_str())));
    }
    if let Some(severity) = query.severity {
        where_parts.push("severity = $severity".to_string());
        vars.push(("severity".to_string(), DbValue::from_t(severity.as_str())));
    }
    if let Some(rule) = query.rule {
        where_parts.push("rule = $rule".to_string());
        vars.push(("rule".to_string(), DbValue::from_t(rule.as_str())));
    }
    if let Some(project) = query
        .project
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if query.include_global {
            where_parts.push(
                "(scope = 'global' OR (scope = 'project' AND project = $project))".to_string(),
            );
        } else {
            where_parts.push("scope = 'project' AND project = $project".to_string());
        }
        vars.push(("project".to_string(), DbValue::from_t(project)));
    }
    let filter = if where_parts.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", where_parts.join(" AND "))
    };
    let sql = format!(
        "SELECT rule, severity, status, scope, project, dedupe_key, evidence, message, \
         action, outcome, created_at, updated_at, applied_at, expires_at, note \
         FROM health_advice{filter} ORDER BY created_at DESC LIMIT $limit;"
    );
    vars.push(("limit".to_string(), DbValue::from_t(limit as i64)));
    let outcome = db
        .smart_query(&sql, bind(vars))
        .await
        .map_err(|error| format!("read health_advice list: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    let mut advices: Vec<HealthAdvice> = rows::object_rows(&rows)
        .into_iter()
        .filter_map(advice_from_row)
        .collect();
    advices.sort_by(|a, b| {
        b.severity
            .rank()
            .cmp(&a.severity.rank())
            .then_with(|| b.created_at.cmp(&a.created_at))
    });
    advices.truncate(limit);
    Ok(advices)
}

/// Reads one advice row by `dedupe_key` regardless of status. `None` means
/// the key is unknown.
pub async fn get_advice(
    db: &dyn Executor,
    dedupe_key: &str,
) -> Result<Option<HealthAdvice>, String> {
    let sql = "SELECT rule, severity, status, scope, project, dedupe_key, evidence, message, \
               action, outcome, created_at, updated_at, applied_at, expires_at, note \
               FROM health_advice WHERE dedupe_key = $key LIMIT 1;";
    let vars = bind(vec![("key".to_string(), DbValue::from_t(dedupe_key))]);
    let outcome = db
        .smart_query(sql, vars)
        .await
        .map_err(|error| format!("read health_advice: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&rows)
        .into_iter()
        .filter_map(advice_from_row)
        .next())
}

/// Reads a bounded `metric_sample` series for the Settings sparkline
/// (WQ-14 T2.2). The metric name is a closed enum, so the query cannot carry
/// free-form content; `days`/`limit` bound the scan.
pub async fn metric_series(
    db: &dyn Executor,
    name: MetricName,
    days: u32,
    limit: usize,
) -> Result<Vec<MetricSample>, String> {
    let days = days.clamp(1, 30);
    let limit = limit.clamp(2, 500);
    let sql = format!(
        "SELECT name, value, unit, scope, project, labels, sampled_at \
         FROM metric_sample WHERE name = $name AND sampled_at > time::now() - {days}d \
         ORDER BY sampled_at ASC LIMIT $limit;"
    );
    let vars = bind(vec![
        ("name".to_string(), DbValue::from_t(name.as_str())),
        ("limit".to_string(), DbValue::from_t(limit as i64)),
    ]);
    let outcome = db
        .smart_query(&sql, vars)
        .await
        .map_err(|error| format!("read metric_sample: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&rows)
        .into_iter()
        .map(|row| {
            let value = rows::numeric_float(rows::field(row, "value"));
            let sampled_at = rows::scalar_string(rows::field(row, "sampled_at"));
            let project = optional_string(rows::field(row, "project"));
            let mut sample = MetricSample::new(name, value, sampled_at);
            if let Some(project) = project {
                sample = sample.with_project(project);
            }
            sample.sanitize();
            sample
        })
        .collect())
}

/// Bounded filter for the WQ-14 T2.3 `/api/v1/metrics` export. Every field is
/// closed or bounded: the metric name is the [`MetricName`] enum, the scope is
/// the [`HealthScope`] enum, `since_secs` is clamped to 60 s..30 d and `limit`
/// to 1..5000.
#[derive(Debug, Clone, Default)]
pub struct MetricQuery {
    pub name: Option<MetricName>,
    pub scope: Option<HealthScope>,
    pub project: Option<String>,
    pub since_secs: u64,
    pub limit: usize,
}

/// Reads the bounded `metric_sample` window for the metrics export. Rows are
/// returned ascending by `sampled_at` (the query takes the newest `limit` and
/// reverses them) so both the JSON and the Prometheus rendering are stable.
/// Unknown metric names and unknown label keys are dropped: a legacy/corrupt
/// row cannot inject free-form content into the export.
pub async fn metric_samples(
    db: &dyn Executor,
    query: &MetricQuery,
) -> Result<Vec<MetricSample>, String> {
    let since = query.since_secs.clamp(60, 30 * 86_400);
    let limit = query.limit.clamp(1, 5_000);
    let mut clauses = vec![format!("sampled_at > time::now() - {since}s")];
    let mut vars = Vars::new();
    if let Some(name) = query.name {
        clauses.push("name = $name".to_string());
        vars.insert("name".to_string(), DbValue::from_t(name.as_str()));
    }
    if let Some(scope) = query.scope {
        clauses.push("scope = $scope".to_string());
        vars.insert("scope".to_string(), DbValue::from_t(scope.as_str()));
    }
    if let Some(project) = query.project.as_deref() {
        clauses.push("project = $project".to_string());
        vars.insert("project".to_string(), DbValue::from_t(project));
    }
    vars.insert("limit".to_string(), DbValue::from_t(limit as i64));
    let sql = format!(
        "SELECT name, value, scope, project, labels, sampled_at FROM metric_sample \
         WHERE {} ORDER BY sampled_at DESC, name ASC LIMIT $limit;",
        clauses.join(" AND ")
    );
    let outcome = db
        .smart_query(&sql, vars)
        .await
        .map_err(|error| format!("read metric_sample: {error}"))?;
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    let mut samples: Vec<MetricSample> = rows::object_rows(&values)
        .into_iter()
        .filter_map(metric_sample_from_row)
        .collect();
    samples.reverse();
    // Stable exposition: same-timestamp samples (the collector writes a whole
    // snapshot in one transaction) get a deterministic order.
    samples.sort_by(|a, b| {
        a.sampled_at
            .cmp(&b.sampled_at)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.scope.cmp(&b.scope))
            .then_with(|| a.project.cmp(&b.project))
            .then_with(|| a.labels.cmp(&b.labels))
    });
    Ok(samples)
}

fn metric_sample_from_row(row: &ibis_db::value::Object) -> Option<MetricSample> {
    let name = MetricName::parse(&rows::scalar_string(rows::field(row, "name")))?;
    let value = rows::numeric_float(rows::field(row, "value"));
    let sampled_at = rows::scalar_string(rows::field(row, "sampled_at"));
    let mut sample = MetricSample::new(name, value, sampled_at);
    if let Some(scope) = HealthScope::parse(&rows::scalar_string(rows::field(row, "scope"))) {
        sample.scope = scope;
    }
    let project = optional_string(rows::field(row, "project"));
    if let Some(project) = project {
        sample = sample.with_project(project);
    }
    sample.labels = labels_from_row(rows::field(row, "labels"));
    sample.sanitize();
    Some(sample)
}

/// Decodes the closed label map. Unknown keys and non-string values are
/// dropped, so a row cannot add a free-form label.
fn labels_from_row(value: &DbValue) -> BTreeMap<MetricLabelKey, String> {
    if matches!(value, DbValue::None | DbValue::Null) {
        return BTreeMap::new();
    }
    let json = value.clone().into_json_value();
    let Some(object) = json.as_object() else {
        return BTreeMap::new();
    };
    let mut labels = BTreeMap::new();
    for (key, value) in object {
        if let (Some(key), Some(value)) = (MetricLabelKey::parse(key), value.as_str()) {
            labels.insert(key, value.to_string());
        }
    }
    labels
}

/// Reads the applied advice whose measured outcome is due for the T2.3
/// rollup: `status='applied'`, an `applied_at` in the last `days` days,
/// oldest first. Bounded by `limit` (clamp 1..500).
pub async fn applied_advice(
    db: &dyn Executor,
    days: u32,
    limit: usize,
) -> Result<Vec<HealthAdvice>, String> {
    let days = days.clamp(1, 90);
    let limit = limit.clamp(1, 500);
    let sql = format!(
        "SELECT rule, severity, status, scope, project, dedupe_key, evidence, message, \
         action, outcome, created_at, updated_at, applied_at, expires_at, note \
         FROM health_advice WHERE status = 'applied' AND applied_at != NONE \
         AND applied_at > time::now() - {days}d ORDER BY applied_at ASC LIMIT $limit;"
    );
    let vars = bind(vec![("limit".to_string(), DbValue::from_t(limit as i64))]);
    let outcome = db
        .smart_query(&sql, vars)
        .await
        .map_err(|error| format!("read applied health_advice: {error}"))?;
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&values)
        .into_iter()
        .filter_map(advice_from_row)
        .collect())
}

/// Reads `system:health.health_state` (the advice engine's hysteresis,
/// cooldown and budget state). A missing or malformed object degrades to the
/// default state: one bad row must not stop advice forever.
pub async fn advice_state(db: &dyn Executor) -> Result<HealthAdviceState, String> {
    let outcome = db
        .smart_query("SELECT health_state FROM system:health;", Vars::new())
        .await
        .map_err(|error| format!("read system:health.health_state: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    let Some(row) = rows::object_rows(&rows).into_iter().next() else {
        return Ok(HealthAdviceState::default());
    };
    let value = rows::field(row, "health_state");
    if matches!(value, DbValue::None | DbValue::Null) {
        return Ok(HealthAdviceState::default());
    }
    match serde_json::from_value::<HealthAdviceState>(value.clone().into_json_value()) {
        Ok(state) => Ok(state),
        Err(error) => {
            tracing::debug!("[HEALTH] undecodable health_state, using defaults: {error}");
            Ok(HealthAdviceState::default())
        }
    }
}

fn advice_from_row(row: &ibis_db::value::Object) -> Option<HealthAdvice> {
    let rule = AdviceRuleId::parse(&rows::scalar_string(rows::field(row, "rule")))?;
    let severity = Severity::parse(&rows::scalar_string(rows::field(row, "severity")))?;
    let status = AdviceStatus::parse(&rows::scalar_string(rows::field(row, "status")))
        .unwrap_or(AdviceStatus::Open);
    let scope = HealthScope::parse(&rows::scalar_string(rows::field(row, "scope")))
        .unwrap_or(HealthScope::Global);
    let project = rows::scalar_string(rows::field(row, "project"));
    let evidence: BTreeMap<MetricName, f64> =
        decode_json(rows::field(row, "evidence")).unwrap_or_default();
    let action: Option<HealthAction> = decode_json(rows::field(row, "action"));
    let outcome: Option<HealthOutcome> = decode_json(rows::field(row, "outcome"));
    let mut advice = HealthAdvice {
        rule,
        severity,
        status,
        scope,
        project: (!project.is_empty()).then_some(project),
        dedupe_key: rows::scalar_string(rows::field(row, "dedupe_key")),
        evidence,
        message: rows::scalar_string(rows::field(row, "message")),
        action,
        outcome,
        created_at: rows::scalar_string(rows::field(row, "created_at")),
        updated_at: rows::scalar_string(rows::field(row, "updated_at")),
        applied_at: optional_string(rows::field(row, "applied_at")),
        expires_at: optional_string(rows::field(row, "expires_at")),
        note: optional_string(rows::field(row, "note")),
    };
    advice.sanitize();
    Some(advice)
}

fn optional_string(value: &DbValue) -> Option<String> {
    let value = rows::scalar_string(value);
    (!value.is_empty()).then_some(value)
}

/// Decodes a driver object/array through the JSON view into the typed
/// contract. `None`/`Null`/malformed shapes are absent values, never errors:
/// one bad advice row must not blank the whole list.
fn decode_json<T: DeserializeOwned>(value: &DbValue) -> Option<T> {
    if matches!(value, DbValue::None | DbValue::Null) {
        return None;
    }
    serde_json::from_value(value.clone().into_json_value()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{obj, rows_of, FakeDb};
    use ibis_core::health::{HealthSection, HealthStatus, MetricSample, Severity};
    use std::sync::Arc;

    fn snapshot_payload(status: &str) -> DbValue {
        let mut payload = ibis_db::value::Object::new();
        payload.insert("schema_version", DbValue::from_t(1i64));
        payload.insert("generated_at", DbValue::from_t("2026-11-30T10:00:00Z"));
        payload.insert("scope", DbValue::from_t("global"));
        payload.insert("status", DbValue::from_t(status));
        payload.insert("version", DbValue::from_t("0.3.0"));
        payload.insert("role", DbValue::from_t("all"));
        payload.insert("uptime_secs", DbValue::from_t(42i64));
        let mut sample = ibis_db::value::Object::new();
        sample.insert("name", DbValue::from_t("memory.current.count"));
        sample.insert("value", DbValue::from_t(7.0f64));
        sample.insert("unit", DbValue::from_t("count"));
        sample.insert("scope", DbValue::from_t("project"));
        sample.insert("sampled_at", DbValue::from_t("2026-11-30T10:00:00Z"));
        let mut sections = ibis_db::value::Object::new();
        sections.insert("memory", DbValue::from_t(vec![DbValue::Object(sample)]));
        payload.insert("sections", DbValue::Object(sections));
        DbValue::Object(payload)
    }

    fn advice_row(rule: &str, severity: &str, project: Option<&str>) -> DbValue {
        let mut row = ibis_db::value::Object::new();
        row.insert("rule", DbValue::from_t(rule));
        row.insert("severity", DbValue::from_t(severity));
        row.insert("status", DbValue::from_t("open"));
        row.insert("scope", DbValue::from_t("global"));
        if let Some(project) = project {
            row.insert("project", DbValue::from_t(project));
        }
        row.insert("dedupe_key", DbValue::from_t(format!("key-{rule}")));
        row.insert("message", DbValue::from_t("63 pending, oldest 21d"));
        row.insert("created_at", DbValue::from_t("2026-11-30T10:00:00Z"));
        row.insert("updated_at", DbValue::from_t("2026-11-30T10:00:00Z"));
        DbValue::Object(row)
    }

    #[tokio::test]
    async fn latest_snapshot_decodes_the_payload_contract() {
        let fake = Arc::new(FakeDb::new(vec![(
            "FROM health_snapshot",
            rows_of(vec![obj(vec![("payload", snapshot_payload("degraded"))])]),
        )]));
        let snapshot = latest_snapshot(fake.as_ref(), None)
            .await
            .expect("read")
            .expect("snapshot");
        assert_eq!(snapshot.status, HealthStatus::Degraded);
        assert_eq!(
            snapshot.section(HealthSection::Memory)[0].name,
            MetricName::MemoryCurrentCount
        );
    }

    #[tokio::test]
    async fn advice_decodes_rows_and_sorts_by_severity() {
        let fake = Arc::new(FakeDb::new(vec![(
            "FROM health_advice",
            rows_of(vec![
                advice_row("review_backlog", "warn", None),
                advice_row("ai_degraded", "error", None),
                advice_row("dead_memory", "info", None),
            ]),
        )]));
        let rows = advice(fake.as_ref(), None, true, false, 5)
            .await
            .expect("advice");
        assert_eq!(rows.len(), 2, "info rows are filtered");
        assert_eq!(rows[0].rule, AdviceRuleId::AiDegraded);
        assert_eq!(rows[0].severity, Severity::Error);
        assert_eq!(rows[1].rule, AdviceRuleId::ReviewBacklog);
    }

    #[tokio::test]
    async fn missing_snapshot_is_none_not_an_error() {
        let fake = Arc::new(FakeDb::default());
        assert!(latest_snapshot(fake.as_ref(), None)
            .await
            .expect("read")
            .is_none());
    }

    #[test]
    fn snapshot_payload_fixture_is_the_typed_contract() {
        // Guard against test-only drift: the helper above must decode into the
        // real snapshot type with no unknown fields.
        let json = snapshot_payload("ok").into_json_value();
        let snapshot: HealthSnapshot = serde_json::from_value(json).expect("payload contract");
        assert_eq!(snapshot.version, "0.3.0");
        assert_eq!(snapshot.sections.len(), 1);
        let _ = MetricSample::new(MetricName::MemoryCurrentCount, 1.0, "2026-11-30T10:00:00Z");
    }

    fn state_object() -> DbValue {
        let mut rule = ibis_db::value::Object::new();
        rule.insert("active", DbValue::from_t(true));
        rule.insert("consecutive", DbValue::from_t(2i64));
        rule.insert("clear_consecutive", DbValue::from_t(0i64));
        rule.insert("last_value", DbValue::from_t(63.0f64));
        rule.insert("last_fired_at", DbValue::from_t("2026-12-01T10:00:00Z"));
        rule.insert("cooldown_until", DbValue::from_t("2026-12-02T10:00:00Z"));
        rule.insert("window_start", DbValue::from_t("2026-12-01T00:00:00Z"));
        rule.insert("confidence", DbValue::from_t(1.0f64));
        let mut rules = ibis_db::value::Object::new();
        rules.insert("review_backlog|global|", DbValue::Object(rule));
        let mut state = ibis_db::value::Object::new();
        state.insert("dry_run", DbValue::from_t(false));
        state.insert("rules", DbValue::Object(rules));
        DbValue::Object(state)
    }

    #[tokio::test]
    async fn advice_state_decodes_the_rule_map_and_defaults_on_garbage() {
        let fake = Arc::new(FakeDb::new(vec![(
            "FROM system:health",
            rows_of(vec![obj(vec![("health_state", state_object())])]),
        )]));
        let state = advice_state(fake.as_ref()).await.expect("state");
        let rule = state
            .rules
            .get("review_backlog|global|")
            .expect("rule state");
        assert!(rule.active);
        assert_eq!(rule.last_value, Some(63.0));
        assert_eq!(rule.confidence, 1.0);
        assert!(!state.dry_run);

        let fake = Arc::new(FakeDb::new(vec![(
            "FROM system:health",
            rows_of(vec![obj(vec![(
                "health_state",
                DbValue::from_t("not-an-object"),
            )])]),
        )]));
        let state = advice_state(fake.as_ref()).await.expect("default state");
        assert!(state.rules.is_empty());
    }

    #[tokio::test]
    async fn list_advice_binds_filters_and_decodes_terminal_rows() {
        let mut dismissed = advice_row("review_backlog", "warn", None);
        let DbValue::Object(object) = &mut dismissed else {
            panic!("object row");
        };
        object.insert("status", DbValue::from_t("dismissed"));
        object.insert("note", DbValue::from_t("checked manually"));
        let fake = Arc::new(FakeDb::new(vec![(
            "FROM health_advice",
            rows_of(vec![dismissed]),
        )]));
        let query = AdviceQuery {
            status: Some(AdviceStatus::Dismissed),
            severity: Some(Severity::Warn),
            rule: Some(AdviceRuleId::ReviewBacklog),
            project: Some("ibis".to_string()),
            include_global: true,
            limit: 10,
        };
        let advice = list_advice(fake.as_ref(), &query)
            .await
            .expect("list advice");
        assert_eq!(advice.len(), 1);
        assert_eq!(advice[0].status, AdviceStatus::Dismissed);
        assert_eq!(advice[0].note.as_deref(), Some("checked manually"));
        let sql = fake.smart_calls.lock().unwrap().join("\n");
        for fragment in [
            "status = $status",
            "severity = $severity",
            "rule = $rule",
            "scope = 'global' OR (scope = 'project' AND project = $project)",
            "LIMIT $limit",
        ] {
            assert!(sql.contains(fragment), "missing {fragment}: {sql}");
        }
    }

    #[tokio::test]
    async fn get_advice_reads_any_status_by_key() {
        let fake = Arc::new(FakeDb::new(vec![(
            "FROM health_advice",
            rows_of(vec![advice_row("task_stuck", "error", Some("ibis"))]),
        )]));
        let advice = get_advice(fake.as_ref(), "key-task_stuck")
            .await
            .expect("get advice")
            .expect("row");
        assert_eq!(advice.rule, AdviceRuleId::TaskStuck);
        assert_eq!(advice.project.as_deref(), Some("ibis"));
        let sql = fake.smart_calls.lock().unwrap().join("\n");
        assert!(sql.contains("dedupe_key = $key"), "{sql}");
        assert!(sql.contains("LIMIT 1"), "{sql}");
    }

    #[tokio::test]
    async fn metric_series_decodes_samples_in_order() {
        let fake = Arc::new(FakeDb::new(vec![(
            "FROM metric_sample",
            rows_of(vec![
                obj(vec![
                    ("name", DbValue::from_t("memory.current.count")),
                    ("value", DbValue::from_t(7.0f64)),
                    ("sampled_at", DbValue::from_t("2026-11-30T10:00:00Z")),
                ]),
                obj(vec![
                    ("name", DbValue::from_t("memory.current.count")),
                    ("value", DbValue::from_t(9.0f64)),
                    ("sampled_at", DbValue::from_t("2026-11-30T11:00:00Z")),
                ]),
            ]),
        )]));
        let samples = metric_series(fake.as_ref(), MetricName::MemoryCurrentCount, 7, 96)
            .await
            .expect("series");
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[1].value, 9.0);
        assert_eq!(samples[1].sampled_at, "2026-11-30T11:00:00Z");
        let sql = fake.smart_calls.lock().unwrap().join("\n");
        assert!(sql.contains("name = $name"), "{sql}");
        assert!(sql.contains("time::now() - 7d"), "{sql}");
        assert!(sql.contains("ORDER BY sampled_at ASC"), "{sql}");
    }

    #[tokio::test]
    async fn metric_samples_decode_labels_scope_and_unknown_rows() {
        let mut labels = ibis_db::value::Object::new();
        labels.insert("kind", DbValue::from_t("fact"));
        labels.insert("query", DbValue::from_t("secret"));
        let fake = Arc::new(FakeDb::new(vec![(
            "FROM metric_sample",
            rows_of(vec![
                obj(vec![
                    ("name", DbValue::from_t("memory.current.count")),
                    ("value", DbValue::from_t(7.0f64)),
                    ("scope", DbValue::from_t("project")),
                    ("project", DbValue::from_t("ibis-assistant")),
                    ("labels", DbValue::Object(labels)),
                    ("sampled_at", DbValue::from_t("2026-11-30T10:00:00Z")),
                ]),
                obj(vec![
                    ("name", DbValue::from_t("unknown.metric")),
                    ("value", DbValue::from_t(1.0f64)),
                    ("sampled_at", DbValue::from_t("2026-11-30T11:00:00Z")),
                ]),
            ]),
        )]));
        let query = MetricQuery {
            name: Some(MetricName::MemoryCurrentCount),
            scope: Some(HealthScope::Project),
            project: Some("ibis-assistant".to_string()),
            since_secs: 3_600,
            limit: 100,
        };
        let samples = metric_samples(fake.as_ref(), &query)
            .await
            .expect("samples");
        assert_eq!(samples.len(), 1, "unknown metric names are dropped");
        let sample = &samples[0];
        assert_eq!(sample.scope, HealthScope::Project);
        assert_eq!(sample.project.as_deref(), Some("ibis-assistant"));
        assert_eq!(
            sample.labels.get(&MetricLabelKey::Kind).map(String::as_str),
            Some("fact")
        );
        assert_eq!(sample.labels.len(), 1, "unknown label keys are dropped");
        assert!(!format!("{sample:?}").contains("secret"));
        let sql = fake.smart_calls.lock().unwrap().join("\n");
        assert!(sql.contains("name = $name"), "{sql}");
        assert!(sql.contains("scope = $scope"), "{sql}");
        assert!(sql.contains("project = $project"), "{sql}");
        assert!(sql.contains("time::now() - 3600s"), "{sql}");
        assert!(sql.contains("LIMIT $limit"), "{sql}");
    }

    #[tokio::test]
    async fn applied_advice_reads_only_applied_rows_with_an_applied_at() {
        let mut row = advice_row("review_backlog", "warn", None);
        let DbValue::Object(object) = &mut row else {
            panic!("object row");
        };
        object.insert("status", DbValue::from_t("applied"));
        object.insert("applied_at", DbValue::from_t("2026-11-20T10:00:00Z"));
        let fake = Arc::new(FakeDb::new(vec![(
            "FROM health_advice",
            rows_of(vec![row]),
        )]));
        let advice = applied_advice(fake.as_ref(), 30, 10)
            .await
            .expect("applied advice");
        assert_eq!(advice.len(), 1);
        assert_eq!(advice[0].status, AdviceStatus::Applied);
        assert_eq!(
            advice[0].applied_at.as_deref(),
            Some("2026-11-20T10:00:00Z")
        );
        let sql = fake.smart_calls.lock().unwrap().join("\n");
        assert!(sql.contains("status = 'applied'"), "{sql}");
        assert!(sql.contains("applied_at != NONE"), "{sql}");
        assert!(sql.contains("time::now() - 30d"), "{sql}");
    }

    #[tokio::test]
    async fn recent_advice_includes_terminal_rows() {
        let mut row = advice_row("review_backlog", "warn", None);
        let DbValue::Object(object) = &mut row else {
            panic!("object row");
        };
        object.insert("status", DbValue::from_t("dismissed"));
        let fake = Arc::new(FakeDb::new(vec![(
            "FROM health_advice",
            rows_of(vec![row]),
        )]));
        let advice = recent_advice(fake.as_ref(), 8, 500)
            .await
            .expect("recent advice");
        assert_eq!(advice.len(), 1);
        assert_eq!(advice[0].status, AdviceStatus::Dismissed);
        assert_eq!(advice[0].rule, AdviceRuleId::ReviewBacklog);
    }
}
