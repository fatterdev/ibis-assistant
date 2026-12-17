//! WQ-14 T2.3 - daily rollup: 7 d/30 d deltas, retention, day statistics,
//! measured advice outcomes and adaptive confidence.
//!
//! The rollup runs on the collector cadence (`health.rollup_secs`, default
//! 24 h) and is fail-open: a DB error is returned to the collector, which logs
//! it and keeps the collector alive. It is idempotent:
//!
//! - the three retention `DELETE`s are age predicates (a second run deletes
//!   nothing new);
//! - the day statistics/deltas/trend are a deterministic projection of
//!   `metric_sample` (no sample is written);
//! - an advice outcome is measured once per stage (`1d`, then `7d`); the
//!   `outcome.stage` marker prevents a second confidence update for the same
//!   stage.
//!
//! Content-free: every key is a closed [`MetricName`] or rule-state key, every
//! value is a number or a UTC day. No query text, memory content or path is
//! read or written.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use ibis_core::config::Config;
use ibis_core::health::{
    HealthAdvice, HealthAdviceState, HealthMetricDelta, HealthMetricStats, HealthOutcome,
    HealthRollup, HealthTrendPoint, MetricName, OutcomeVerdict,
};
use ibis_db::executor::{Executor, Vars};
use ibis_db::value::{Datetime, Value};
use ibis_search::rows;

use super::actions::MIN_CONFIDENCE;
use super::advice;

/// Settings headline metrics carried in the bounded 30-day trend series.
/// The Settings metric selector uses exactly these six names (T2.2); keeping
/// the series to this closed list bounds `health_state` growth.
pub const TREND_METRICS: &[MetricName] = &[
    MetricName::MemoryCurrentCount,
    MetricName::MemoryPendingReviewCount,
    MetricName::StorageDbBytes,
    MetricName::RuntimeDbLatencyMs,
    MetricName::UsageToolCallsCount,
    MetricName::AiErrorsRatio,
];

/// Terminal `health_advice` retention (spec 6.5).
pub const ADVICE_RETENTION_DAYS: u32 = 90;

/// Trend window persisted in `health_state.rollup`.
pub const TREND_DAYS: u32 = 30;

/// Hard cap on the rolling-24 h raw read. The expected volume is ~20 k rows
/// (light metrics every 60 s + full metrics every 15 min); the cap keeps a
/// pathological store from stalling the daily job.
const DAY_SAMPLES_LIMIT: usize = 100_000;

/// Applied advice evaluated per rollup (bounded; the 90-day retention bounds
/// the table independently).
const APPLIED_LIMIT: usize = 200;

/// Relative deadband for the improved/worse verdict. All rule metrics are
/// "lower is better" (bytes, counts, ratios, latency, lag, backlog), so a
/// decrease of at least 2 % is improved and an increase of at least 2 % is
/// worse; anything inside the deadband is unchanged.
const VERDICT_DEADBAND: f64 = 0.02;

const CONFIDENCE_IMPROVED: f64 = 0.05;
const CONFIDENCE_UNCHANGED: f64 = -0.02;
const CONFIDENCE_WORSE: f64 = -0.10;

/// One persisted rollup run summary (content-free; used for logging and
/// evidence).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RollupOutcome {
    pub generated_at: String,
    pub day: String,
    pub metric_count: usize,
    pub delta_count: usize,
    pub outcome_count: usize,
    pub confidence_updates: usize,
    pub degraded_rules: Vec<String>,
    pub warnings: Vec<String>,
}

/// One due advice measurement: the target metric and the `after` sample.
#[derive(Debug, Clone, PartialEq)]
pub struct OutcomeMeasurement {
    pub dedupe_key: String,
    pub stage: &'static str,
    pub metric: MetricName,
    pub before: f64,
    pub after: f64,
}

/// The pure result of one rollup, before the transaction is written.
#[derive(Debug, Clone, Default)]
pub struct RollupPlan {
    pub state: HealthAdviceState,
    pub rollup: HealthRollup,
    pub outcomes: Vec<(String, HealthOutcome)>,
    pub confidence_updates: usize,
}

/// Runs the daily rollup. The caller (collector) owns the cadence and the
/// fail-open logging; `now` is injected for tests.
pub async fn run(
    db: &dyn Executor,
    cfg: &Config,
    now: DateTime<Utc>,
) -> Result<RollupOutcome, String> {
    let mut warnings = Vec::new();
    let state = ibis_search::health::advice_state(db).await?;

    let day_samples = read_day_samples(db).await?;
    if day_samples.len() >= DAY_SAMPLES_LIMIT {
        warnings.push(
            "metric_sample day window hit the row cap; day statistics are truncated".to_string(),
        );
    }
    let names = unique_names(&day_samples);
    let mut baselines = BTreeMap::new();
    for name in &names {
        let d7 = match metric_first(db, *name, 7).await {
            Ok(value) => value,
            Err(error) => {
                warnings.push(error);
                None
            }
        };
        let d30 = match metric_first(db, *name, 30).await {
            Ok(value) => value,
            Err(error) => {
                warnings.push(error);
                None
            }
        };
        if let (Some(d7), Some(d30)) = (d7, d30) {
            baselines.insert(*name, (d7, d30));
        }
    }

    let trend = match read_trend(db).await {
        Ok(trend) => trend,
        Err(error) => {
            warnings.push(error);
            BTreeMap::new()
        }
    };

    let applied = ibis_search::health::applied_advice(db, 30, APPLIED_LIMIT).await?;
    let measurements = measure_outcomes(db, &applied, now, &mut warnings).await;

    let plan = plan(
        &state,
        &day_samples,
        &baselines,
        trend,
        &applied,
        &measurements,
        now,
    );
    persist(db, cfg, &plan).await?;

    Ok(RollupOutcome {
        generated_at: plan.rollup.generated_at.clone(),
        day: plan.rollup.day.clone(),
        metric_count: plan.rollup.metrics.len(),
        delta_count: plan.rollup.deltas.len(),
        outcome_count: plan.outcomes.len(),
        confidence_updates: plan.confidence_updates,
        degraded_rules: plan.rollup.degraded_rules.clone(),
        warnings,
    })
}

fn unique_names(samples: &[(MetricName, f64)]) -> Vec<MetricName> {
    let mut names: Vec<MetricName> = samples.iter().map(|(name, _)| *name).collect();
    names.sort();
    names.dedup();
    names
}

/// Pure planner: day stats + baselines -> deltas/trend; measurements -> the
/// outcome audit and the confidence update. No I/O, so the idempotence and
/// arithmetic are unit-testable without a database.
pub fn plan(
    state: &HealthAdviceState,
    day_samples: &[(MetricName, f64)],
    baselines: &BTreeMap<MetricName, (f64, f64)>,
    trend: BTreeMap<MetricName, Vec<HealthTrendPoint>>,
    applied: &[HealthAdvice],
    measurements: &[OutcomeMeasurement],
    now: DateTime<Utc>,
) -> RollupPlan {
    let metrics = day_stats(day_samples);
    let deltas = compute_deltas(&metrics, baselines);
    let growth_7d_ratio = deltas
        .get(&MetricName::StorageDbBytes)
        .and_then(|delta| delta.ratio_7d);
    let growth_30d_ratio = deltas
        .get(&MetricName::StorageDbBytes)
        .and_then(|delta| delta.ratio_30d);

    let mut next_state = state.clone();
    let mut outcomes = Vec::new();
    let mut confidence_updates = 0;
    for measurement in measurements {
        let Some(advice) = applied
            .iter()
            .find(|advice| advice.dedupe_key == measurement.dedupe_key)
        else {
            continue;
        };
        // Defensive idempotence: `measure_outcomes` already skips a recorded
        // stage, but a caller must never double-apply confidence either.
        if advice
            .outcome
            .as_ref()
            .and_then(|outcome| outcome.stage.as_deref())
            == Some(measurement.stage)
        {
            continue;
        }
        let verdict = verdict_for(measurement.before, measurement.after);
        let outcome = HealthOutcome {
            metric: measurement.metric,
            before: measurement.before,
            after: measurement.after,
            delta: measurement.after - measurement.before,
            verdict,
            applied_by: advice
                .outcome
                .as_ref()
                .and_then(|outcome| outcome.applied_by.clone()),
            stage: Some(measurement.stage.to_string()),
            measured_at: Some(rfc3339(now)),
        };
        let key = advice::state_key(advice.rule, advice.scope, advice.project.as_deref());
        let rule = next_state.rules.entry(key).or_default();
        rule.confidence = next_confidence(rule.confidence, verdict);
        confidence_updates += 1;
        outcomes.push((measurement.dedupe_key.clone(), outcome));
    }

    let mut degraded_rules: Vec<String> = next_state
        .rules
        .iter()
        .filter(|(_, rule)| rule.confidence < MIN_CONFIDENCE)
        .map(|(key, _)| key.clone())
        .collect();
    degraded_rules.sort();

    let rollup = HealthRollup {
        generated_at: rfc3339(now),
        day: now.date_naive().format("%Y-%m-%d").to_string(),
        window_days: TREND_DAYS,
        metrics,
        deltas,
        trend: bounded_trend(trend),
        growth_7d_ratio,
        growth_30d_ratio,
        degraded_rules,
    };
    next_state.rollup = Some(rollup.clone());
    RollupPlan {
        state: next_state,
        rollup,
        outcomes,
        confidence_updates,
    }
}

/// Daily statistics for every metric present in the rolling 24 h window.
/// `last` is the newest sample (used as the delta current value).
pub fn day_stats(samples: &[(MetricName, f64)]) -> BTreeMap<MetricName, HealthMetricStats> {
    let mut values: BTreeMap<MetricName, Vec<f64>> = BTreeMap::new();
    for (name, value) in samples {
        if value.is_finite() {
            values.entry(*name).or_default().push(*value);
        }
    }
    values
        .into_iter()
        .filter_map(|(name, mut values)| {
            if values.is_empty() {
                return None;
            }
            let last = *values.last().expect("non-empty");
            values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
            let count = values.len() as u64;
            let sum: f64 = values.iter().sum();
            Some((
                name,
                HealthMetricStats {
                    count,
                    min: values[0],
                    max: *values.last().expect("non-empty"),
                    mean: sum / count as f64,
                    p50: percentile(&values, 50.0),
                    p95: percentile(&values, 95.0),
                    last,
                },
            ))
        })
        .collect()
}

/// Linear-interpolation percentile on an ascending slice (`p` in 0..=100).
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = (p.clamp(0.0, 100.0) / 100.0) * (sorted.len() - 1) as f64;
    let lower = rank.floor() as usize;
    let upper = rank.ceil() as usize;
    let weight = rank - lower as f64;
    sorted[lower] * (1.0 - weight) + sorted[upper] * weight
}

fn compute_deltas(
    metrics: &BTreeMap<MetricName, HealthMetricStats>,
    baselines: &BTreeMap<MetricName, (f64, f64)>,
) -> BTreeMap<MetricName, HealthMetricDelta> {
    let mut deltas = BTreeMap::new();
    for (name, stats) in metrics {
        let Some((d7, d30)) = baselines.get(name).copied() else {
            continue;
        };
        if !d7.is_finite() || !d30.is_finite() {
            continue;
        }
        let delta_7d = stats.last - d7;
        let delta_30d = stats.last - d30;
        deltas.insert(
            *name,
            HealthMetricDelta {
                current: stats.last,
                d7,
                d30,
                delta_7d,
                delta_30d,
                ratio_7d: (d7 != 0.0).then_some(delta_7d / d7),
                ratio_30d: (d30 != 0.0).then_some(delta_30d / d30),
            },
        );
    }
    deltas
}

/// Bounds the trend series to the closed headline set and the last
/// [`TREND_DAYS`] UTC days.
fn bounded_trend(
    trend: BTreeMap<MetricName, Vec<HealthTrendPoint>>,
) -> BTreeMap<MetricName, Vec<HealthTrendPoint>> {
    let mut bounded = BTreeMap::new();
    for (name, mut points) in trend {
        if !TREND_METRICS.contains(&name) {
            continue;
        }
        points.sort_by(|a, b| a.day.cmp(&b.day));
        if points.len() > TREND_DAYS as usize {
            points.drain(0..points.len() - TREND_DAYS as usize);
        }
        if !points.is_empty() {
            bounded.insert(name, points);
        }
    }
    bounded
}

/// Verdict for a "lower is better" metric with a 2 % relative deadband.
pub fn verdict_for(before: f64, after: f64) -> OutcomeVerdict {
    if !before.is_finite() || !after.is_finite() {
        return OutcomeVerdict::Unknown;
    }
    let delta = after - before;
    if delta.abs() <= f64::EPSILON {
        return OutcomeVerdict::Unchanged;
    }
    let ratio = delta / before.abs().max(1e-9);
    if ratio <= -VERDICT_DEADBAND {
        OutcomeVerdict::Improved
    } else if ratio >= VERDICT_DEADBAND {
        OutcomeVerdict::Worse
    } else {
        OutcomeVerdict::Unchanged
    }
}

/// Adaptive confidence: +0.05 improved, -0.02 unchanged, -0.10 worse,
/// clamped to 0..=1 and rounded to 3 decimals. Below 0.3 the T2.1 executor
/// degrades the rule to `advise` (`actions::MIN_CONFIDENCE`).
pub fn next_confidence(current: f64, verdict: OutcomeVerdict) -> f64 {
    let delta = match verdict {
        OutcomeVerdict::Improved => CONFIDENCE_IMPROVED,
        OutcomeVerdict::Unchanged => CONFIDENCE_UNCHANGED,
        OutcomeVerdict::Worse => CONFIDENCE_WORSE,
        OutcomeVerdict::Unknown => 0.0,
    };
    let next = (current + delta).clamp(0.0, 1.0);
    (next * 1_000.0).round() / 1_000.0
}

/// Highest due measurement stage: `7d` wins over a missed `1d`, and a stage
/// already recorded in `outcome.stage` is never measured twice.
pub fn due_stage(
    applied_at: DateTime<Utc>,
    outcome_stage: Option<&str>,
    now: DateTime<Utc>,
) -> Option<(&'static str, DateTime<Utc>)> {
    let due7 = applied_at + ChronoDuration::days(7);
    let due1 = applied_at + ChronoDuration::days(1);
    if now >= due7 && outcome_stage != Some("7d") {
        Some(("7d", due7))
    } else if now >= due1 && !matches!(outcome_stage, Some("1d") | Some("7d")) {
        Some(("1d", due1))
    } else {
        None
    }
}

/// The metric the rollup measures for an applied advice. `health.action.rows`
/// is a direct-effect audit metric, not a time series: for those actions the
/// rule's primary evidence metric (e.g. `storage.db.bytes`) is measured
/// instead. The returned `before` is the evidence value at apply time.
pub fn measurement_target(advice: &HealthAdvice) -> Option<(MetricName, f64)> {
    let primary = advice.evidence.keys().next().copied();
    let metric = match advice.outcome.as_ref() {
        Some(outcome) if outcome.metric != MetricName::HealthActionRows => outcome.metric,
        _ => primary?,
    };
    if metric == MetricName::HealthActionRows {
        return None;
    }
    let before = match advice.outcome.as_ref() {
        Some(outcome) if outcome.metric == metric => outcome.before,
        _ => advice.evidence.get(&metric).copied().unwrap_or(0.0),
    };
    Some((metric, before))
}

async fn read_day_samples(db: &dyn Executor) -> Result<Vec<(MetricName, f64)>, String> {
    let sql = format!(
        "SELECT name, value FROM metric_sample WHERE sampled_at > time::now() - 1d \
         ORDER BY name ASC, sampled_at ASC LIMIT {DAY_SAMPLES_LIMIT};"
    );
    let outcome = db
        .execute(&sql)
        .await
        .map_err(|error| format!("read metric_sample day window: {error}"))?;
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    let mut samples = Vec::new();
    for row in rows::object_rows(&values) {
        let Some(name) = MetricName::parse(&rows::scalar_string(rows::field(row, "name"))) else {
            continue;
        };
        let value = rows::numeric_float(rows::field(row, "value"));
        if value.is_finite() {
            samples.push((name, value));
        }
    }
    Ok(samples)
}

async fn metric_first(
    db: &dyn Executor,
    name: MetricName,
    days: u32,
) -> Result<Option<f64>, String> {
    let days = days.clamp(1, 365);
    let sql = format!(
        "SELECT * FROM metric_sample WHERE name = $name \
         AND sampled_at > time::now() - {days}d ORDER BY sampled_at ASC LIMIT 1;"
    );
    let mut vars = Vars::new();
    vars.insert("name".to_string(), Value::from_t(name.as_str()));
    let outcome = db
        .smart_query(&sql, vars)
        .await
        .map_err(|error| format!("read {name} baseline ({days}d): {error}"))?;
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&values)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "value")))
        .filter(|value| value.is_finite()))
}

async fn read_trend(
    db: &dyn Executor,
) -> Result<BTreeMap<MetricName, Vec<HealthTrendPoint>>, String> {
    let sql = format!(
        "SELECT name, math::floor(time::unix(sampled_at) / 86400) AS day, \
         count() AS count, math::mean(value) AS mean, math::min(value) AS min, \
         math::max(value) AS max FROM metric_sample \
         WHERE sampled_at > time::now() - {TREND_DAYS}d GROUP BY name, day ORDER BY day ASC;"
    );
    let outcome = db
        .execute(&sql)
        .await
        .map_err(|error| format!("read metric_sample trend: {error}"))?;
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    let mut trend: BTreeMap<MetricName, Vec<HealthTrendPoint>> = BTreeMap::new();
    for row in rows::object_rows(&values) {
        let Some(name) = MetricName::parse(&rows::scalar_string(rows::field(row, "name"))) else {
            continue;
        };
        if !TREND_METRICS.contains(&name) {
            continue;
        }
        let epoch_day = rows::numeric_float(rows::field(row, "day")) as i64;
        let Some(day) = DateTime::<Utc>::from_timestamp(epoch_day.saturating_mul(86_400), 0) else {
            continue;
        };
        let count = rows::numeric_float(rows::field(row, "count")).max(0.0) as u64;
        if count == 0 {
            continue;
        }
        trend.entry(name).or_default().push(HealthTrendPoint {
            day: day.format("%Y-%m-%d").to_string(),
            count,
            mean: rows::numeric_float(rows::field(row, "mean")),
            min: rows::numeric_float(rows::field(row, "min")),
            max: rows::numeric_float(rows::field(row, "max")),
        });
    }
    Ok(trend)
}

async fn measure_outcomes(
    db: &dyn Executor,
    applied: &[HealthAdvice],
    now: DateTime<Utc>,
    warnings: &mut Vec<String>,
) -> Vec<OutcomeMeasurement> {
    let mut measurements = Vec::new();
    for advice in applied {
        let Some(applied_at) = advice.applied_at.as_deref().and_then(parse_ts) else {
            continue;
        };
        let stage = advice
            .outcome
            .as_ref()
            .and_then(|outcome| outcome.stage.as_deref());
        let Some((stage, target)) = due_stage(applied_at, stage, now) else {
            continue;
        };
        let Some((metric, before)) = measurement_target(advice) else {
            continue;
        };
        match metric_value_between(db, metric, applied_at, target).await {
            Ok(Some(after)) => measurements.push(OutcomeMeasurement {
                dedupe_key: advice.dedupe_key.clone(),
                stage,
                metric,
                before,
                after,
            }),
            Ok(None) => {}
            Err(error) => warnings.push(error),
        }
    }
    measurements
}

/// Latest sample of `name` in `(from, to]`, falling back to the latest sample
/// after `from` when the exact window is empty (collector was off).
async fn metric_value_between(
    db: &dyn Executor,
    name: MetricName,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Option<f64>, String> {
    let mut vars = Vars::new();
    vars.insert("name".to_string(), Value::from_t(name.as_str()));
    vars.insert("from".to_string(), Value::Datetime(Datetime::from(from)));
    vars.insert("to".to_string(), Value::Datetime(Datetime::from(to)));
    let sql = "SELECT * FROM metric_sample WHERE name = $name \
               AND sampled_at > $from AND sampled_at <= $to \
               ORDER BY sampled_at DESC LIMIT 1;";
    if let Some(value) = first_value(db, sql, vars.clone()).await? {
        return Ok(Some(value));
    }
    let sql = "SELECT * FROM metric_sample WHERE name = $name \
               AND sampled_at > $from ORDER BY sampled_at DESC LIMIT 1;";
    first_value(db, sql, vars).await
}

async fn first_value(db: &dyn Executor, sql: &str, vars: Vars) -> Result<Option<f64>, String> {
    let outcome = db
        .smart_query(sql, vars)
        .await
        .map_err(|error| format!("read metric_sample outcome: {error}"))?;
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&values)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "value")))
        .filter(|value| value.is_finite()))
}

async fn persist(db: &dyn Executor, cfg: &Config, plan: &RollupPlan) -> Result<(), String> {
    let mut sql = String::from("BEGIN TRANSACTION;\n");
    let mut vars = Vars::new();
    for (index, (key, outcome)) in plan.outcomes.iter().enumerate() {
        sql.push_str(&format!(
            "UPDATE health_advice SET outcome = $o{index}, updated_at = time::now() \
             WHERE dedupe_key = $k{index} AND status = 'applied';\n"
        ));
        vars.insert(format!("o{index}"), advice::outcome_value(outcome));
        vars.insert(format!("k{index}"), Value::from_t(key.as_str()));
    }
    sql.push_str(
        "UPSERT system:health SET health_state = $health_state, \
         last_rollup_at = time::now();\n",
    );
    vars.insert("health_state".to_string(), advice::state_value(&plan.state));
    sql.push_str(&prune_sql(cfg));
    sql.push_str("COMMIT TRANSACTION;\n");
    db.smart_query(&sql, vars)
        .await
        .map(|_| ())
        .map_err(|error| format!("persist health rollup: {error}"))
}

/// The retention statements. The config values are clamped again so an
/// unresolved/unvalidated config can never produce a destructive window.
pub fn prune_sql(cfg: &Config) -> String {
    let retention = cfg.health.retention_days.clamp(7, 365);
    let snapshot = cfg.health.snapshot_retention_days.clamp(1, 90);
    format!(
        "{}\n\
         DELETE metric_sample WHERE sampled_at < time::now() - {retention}d;\n\
         DELETE health_snapshot WHERE generated_at < time::now() - {snapshot}d;\n\
         DELETE health_advice WHERE status IN ['applied', 'dismissed', 'expired'] \
         AND updated_at < time::now() - {ADVICE_RETENTION_DAYS}d;\n",
        advice::ADVICE_EXPIRE_SQL
    )
}

fn rfc3339(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn parse_ts(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibis_core::health::{AdviceRuleId, AdviceRuleState, HealthScope, Severity};

    fn at(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .expect("timestamp")
            .with_timezone(&Utc)
    }

    fn sample(name: MetricName, value: f64) -> (MetricName, f64) {
        (name, value)
    }

    fn baselines(pairs: &[(MetricName, f64, f64)]) -> BTreeMap<MetricName, (f64, f64)> {
        pairs
            .iter()
            .map(|(name, d7, d30)| (*name, (*d7, *d30)))
            .collect()
    }

    fn advice(
        rule: AdviceRuleId,
        metric: MetricName,
        before: f64,
        applied_at: &str,
        stage: Option<&str>,
    ) -> HealthAdvice {
        let mut advice = HealthAdvice::new(
            rule,
            Severity::Warn,
            HealthScope::Global,
            None,
            "0123456789abcdef0123456789abcdef",
            "test advice",
        )
        .with_evidence(metric, before);
        advice.status = ibis_core::health::AdviceStatus::Applied;
        advice.applied_at = Some(applied_at.to_string());
        advice.outcome = Some(HealthOutcome {
            metric,
            before,
            after: before,
            delta: 0.0,
            verdict: OutcomeVerdict::Unknown,
            applied_by: Some("manual".to_string()),
            stage: stage.map(str::to_string),
            measured_at: None,
        });
        advice
    }

    #[test]
    fn day_stats_compute_min_max_mean_median_and_p95() {
        let samples = vec![
            sample(MetricName::RuntimeDbLatencyMs, 10.0),
            sample(MetricName::RuntimeDbLatencyMs, 20.0),
            sample(MetricName::RuntimeDbLatencyMs, 30.0),
            sample(MetricName::RuntimeDbLatencyMs, 40.0),
            sample(MetricName::RuntimeDbLatencyMs, 50.0),
        ];
        let stats = day_stats(&samples);
        let latency = stats
            .get(&MetricName::RuntimeDbLatencyMs)
            .expect("latency stats");
        assert_eq!(latency.count, 5);
        assert_eq!(latency.min, 10.0);
        assert_eq!(latency.max, 50.0);
        assert_eq!(latency.mean, 30.0);
        assert_eq!(latency.p50, 30.0);
        assert_eq!(latency.p95, 48.0);
        assert_eq!(latency.last, 50.0);
        assert_eq!(percentile(&[10.0, 20.0], 50.0), 15.0);
        assert_eq!(percentile(&[], 95.0), 0.0);
    }

    #[test]
    fn deltas_and_growth_ratio_come_from_the_baselines() {
        let samples = vec![
            sample(MetricName::StorageDbBytes, 1_000.0),
            sample(MetricName::StorageDbBytes, 1_500.0),
        ];
        let stats = day_stats(&samples);
        let deltas = compute_deltas(
            &stats,
            &baselines(&[(MetricName::StorageDbBytes, 1_200.0, 1_000.0)]),
        );
        let delta = deltas
            .get(&MetricName::StorageDbBytes)
            .expect("storage delta");
        assert_eq!(delta.current, 1_500.0);
        assert_eq!(delta.d7, 1_200.0);
        assert_eq!(delta.d30, 1_000.0);
        assert_eq!(delta.delta_7d, 300.0);
        assert_eq!(delta.delta_30d, 500.0);
        assert!((delta.ratio_7d.unwrap() - 0.25).abs() < 1e-12);
        assert!((delta.ratio_30d.unwrap() - 0.5).abs() < 1e-12);
    }

    #[test]
    fn zero_baseline_has_no_ratio() {
        let stats = day_stats(&[sample(MetricName::MemoryCurrentCount, 3.0)]);
        let deltas = compute_deltas(
            &stats,
            &baselines(&[(MetricName::MemoryCurrentCount, 0.0, 0.0)]),
        );
        let delta = deltas.get(&MetricName::MemoryCurrentCount).expect("delta");
        assert_eq!(delta.ratio_7d, None);
        assert_eq!(delta.ratio_30d, None);
        assert_eq!(delta.delta_7d, 3.0);
    }

    #[test]
    fn verdict_uses_a_two_percent_deadband() {
        assert_eq!(verdict_for(100.0, 90.0), OutcomeVerdict::Improved);
        assert_eq!(verdict_for(100.0, 110.0), OutcomeVerdict::Worse);
        assert_eq!(verdict_for(100.0, 99.0), OutcomeVerdict::Unchanged);
        assert_eq!(verdict_for(100.0, 101.0), OutcomeVerdict::Unchanged);
        assert_eq!(verdict_for(0.0, 0.0), OutcomeVerdict::Unchanged);
        assert_eq!(verdict_for(0.0, 1.0), OutcomeVerdict::Worse);
        assert_eq!(verdict_for(1.0, 0.0), OutcomeVerdict::Improved);
        assert_eq!(verdict_for(f64::NAN, 1.0), OutcomeVerdict::Unknown);
    }

    #[test]
    fn confidence_moves_by_the_spec_deltas_and_clamps() {
        assert_eq!(next_confidence(0.5, OutcomeVerdict::Improved), 0.55);
        assert_eq!(next_confidence(0.5, OutcomeVerdict::Unchanged), 0.48);
        assert_eq!(next_confidence(0.5, OutcomeVerdict::Worse), 0.4);
        assert_eq!(next_confidence(1.0, OutcomeVerdict::Improved), 1.0);
        assert_eq!(next_confidence(0.0, OutcomeVerdict::Worse), 0.0);
        assert_eq!(next_confidence(0.5, OutcomeVerdict::Unknown), 0.5);
    }

    #[test]
    fn due_stage_prefers_seven_days_and_never_repeats() {
        let applied = at("2026-11-01T00:00:00Z");
        assert_eq!(due_stage(applied, None, at("2026-11-01T12:00:00Z")), None);
        assert_eq!(
            due_stage(applied, None, at("2026-11-02T00:00:00Z")).map(|(stage, _)| stage),
            Some("1d")
        );
        assert_eq!(
            due_stage(applied, Some("1d"), at("2026-11-02T01:00:00Z")),
            None
        );
        assert_eq!(
            due_stage(applied, Some("1d"), at("2026-11-08T00:00:00Z")).map(|(stage, _)| stage),
            Some("7d")
        );
        assert_eq!(
            due_stage(applied, Some("7d"), at("2026-12-08T00:00:00Z")),
            None
        );
        assert_eq!(
            due_stage(applied, None, at("2026-11-08T00:00:00Z")).map(|(stage, _)| stage),
            Some("7d"),
            "a missed 1d stage is superseded by the 7d stage"
        );
    }

    #[test]
    fn measurement_target_falls_back_from_the_action_audit_metric() {
        let mut storage = advice(
            AdviceRuleId::StorageGrowth,
            MetricName::StorageDbBytes,
            1_000.0,
            "2026-11-01T00:00:00Z",
            None,
        );
        storage.outcome.as_mut().unwrap().metric = MetricName::HealthActionRows;
        assert_eq!(
            measurement_target(&storage),
            Some((MetricName::StorageDbBytes, 1_000.0))
        );

        let ingest = advice(
            AdviceRuleId::StaleIndex,
            MetricName::GitIngestLagCommits,
            38.0,
            "2026-11-01T00:00:00Z",
            None,
        );
        assert_eq!(
            measurement_target(&ingest),
            Some((MetricName::GitIngestLagCommits, 38.0))
        );
    }

    #[test]
    fn plan_measures_once_and_updates_confidence_once() {
        let mut state = HealthAdviceState::default();
        state.rules.insert(
            "storage_growth|global|".to_string(),
            AdviceRuleState {
                active: true,
                confidence: 0.5,
                ..Default::default()
            },
        );
        let applied = vec![advice(
            AdviceRuleId::StorageGrowth,
            MetricName::StorageDbBytes,
            1_200.0,
            "2026-11-01T00:00:00Z",
            None,
        )];
        let measurements = vec![OutcomeMeasurement {
            dedupe_key: applied[0].dedupe_key.clone(),
            stage: "7d",
            metric: MetricName::StorageDbBytes,
            before: 1_200.0,
            after: 1_400.0,
        }];
        let day_samples = vec![sample(MetricName::StorageDbBytes, 1_400.0)];
        let plan = plan(
            &state,
            &day_samples,
            &baselines(&[(MetricName::StorageDbBytes, 1_200.0, 1_000.0)]),
            BTreeMap::new(),
            &applied,
            &measurements,
            at("2026-11-08T00:00:00Z"),
        );
        assert_eq!(plan.outcomes.len(), 1);
        let outcome = &plan.outcomes[0].1;
        assert_eq!(outcome.verdict, OutcomeVerdict::Worse);
        assert_eq!(outcome.stage.as_deref(), Some("7d"));
        assert_eq!(outcome.after, 1_400.0);
        assert_eq!(outcome.delta, 200.0);
        assert_eq!(
            plan.state
                .rules
                .get("storage_growth|global|")
                .expect("rule state")
                .confidence,
            0.4
        );
        assert_eq!(plan.confidence_updates, 1);
        let rollup = plan.rollup;
        assert_eq!(rollup.day, "2026-11-08");
        assert!((rollup.growth_7d_ratio.unwrap() - (1_400.0 - 1_200.0) / 1_200.0).abs() < 1e-12);
        assert!(plan.state.rollup.is_some());
        assert!(rollup.degraded_rules.is_empty());
    }

    #[test]
    fn plan_is_idempotent_when_the_stage_is_already_recorded() {
        let mut state = HealthAdviceState::default();
        state.rules.insert(
            "storage_growth|global|".to_string(),
            AdviceRuleState {
                active: true,
                confidence: 0.4,
                ..Default::default()
            },
        );
        let applied = vec![advice(
            AdviceRuleId::StorageGrowth,
            MetricName::StorageDbBytes,
            1_200.0,
            "2026-11-01T00:00:00Z",
            Some("7d"),
        )];
        let measurements = vec![OutcomeMeasurement {
            dedupe_key: applied[0].dedupe_key.clone(),
            stage: "7d",
            metric: MetricName::StorageDbBytes,
            before: 1_200.0,
            after: 1_400.0,
        }];
        let plan = plan(
            &state,
            &[sample(MetricName::StorageDbBytes, 1_400.0)],
            &baselines(&[(MetricName::StorageDbBytes, 1_200.0, 1_000.0)]),
            BTreeMap::new(),
            &applied,
            &measurements,
            at("2026-11-08T00:00:00Z"),
        );
        assert!(
            plan.outcomes.is_empty(),
            "the recorded stage is not re-applied"
        );
        assert_eq!(
            plan.state
                .rules
                .get("storage_growth|global|")
                .expect("rule state")
                .confidence,
            0.4
        );
        assert_eq!(plan.confidence_updates, 0);
    }

    #[test]
    fn plan_flags_rules_below_the_auto_safe_floor() {
        let mut state = HealthAdviceState::default();
        state.rules.insert(
            "storage_growth|global|".to_string(),
            AdviceRuleState {
                active: true,
                confidence: 0.32,
                ..Default::default()
            },
        );
        let applied = vec![advice(
            AdviceRuleId::StorageGrowth,
            MetricName::StorageDbBytes,
            1_200.0,
            "2026-11-01T00:00:00Z",
            None,
        )];
        let plan = plan(
            &state,
            &[sample(MetricName::StorageDbBytes, 1_400.0)],
            &baselines(&[(MetricName::StorageDbBytes, 1_200.0, 1_000.0)]),
            BTreeMap::new(),
            &applied,
            &[OutcomeMeasurement {
                dedupe_key: applied[0].dedupe_key.clone(),
                stage: "7d",
                metric: MetricName::StorageDbBytes,
                before: 1_200.0,
                after: 1_400.0,
            }],
            at("2026-11-08T00:00:00Z"),
        );
        assert_eq!(plan.rollup.degraded_rules, vec!["storage_growth|global|"]);
    }

    #[test]
    fn trend_is_bounded_to_the_headline_metrics_and_thirty_days() {
        let mut trend = BTreeMap::new();
        trend.insert(
            MetricName::StorageDbBytes,
            (0..40)
                .map(|index| HealthTrendPoint {
                    day: format!("2026-10-{:02}", (index % 28) + 1),
                    count: 1,
                    mean: index as f64,
                    min: index as f64,
                    max: index as f64,
                })
                .collect(),
        );
        let bounded = bounded_trend(trend);
        assert_eq!(
            bounded
                .get(&MetricName::StorageDbBytes)
                .expect("storage trend")
                .len(),
            TREND_DAYS as usize
        );
    }

    #[test]
    fn prune_sql_uses_clamped_retention_and_expires_advice() {
        let mut cfg = Config::default();
        cfg.health.retention_days = 1;
        cfg.health.snapshot_retention_days = 0;
        let sql = prune_sql(&cfg);
        assert!(sql.contains("time::now() - 7d"), "{sql}");
        assert!(sql.contains("time::now() - 1d"), "{sql}");
        assert!(sql.contains("time::now() - 90d"), "{sql}");
        assert!(sql.contains("expires_at < time::now()"), "{sql}");
        assert!(sql.contains("status IN ['applied', 'dismissed', 'expired']"));
    }
}
