//! WQ-14 T2.3 - live daily rollup on SurrealDB 4.0.0.
//!
//! Scratch sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). Skips gracefully when unreachable unless `IBIS_LIVE_REQUIRED=1`.
//! Seeds metric samples across days, applied advice and terminal rows, runs
//! the rollup twice and asserts deltas, prune, outcomes, confidence and
//! idempotence.

use std::sync::Arc;

use ibis_core::config::Config;
use ibis_core::health::{MetricName, OutcomeVerdict};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_search::rows;
use ibis_server::health::rollup;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 768;

const KEY_STORAGE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY_REVIEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const KEY_TASK: &str = "cccccccccccccccccccccccccccccccc";
const KEY_OLD_APPLIED: &str = "dddddddddddddddddddddddddddddddd";
const KEY_OLD_DISMISSED: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const KEY_OLD_OPEN: &str = "ffffffffffffffffffffffffffffffff";

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t23_rollup_{}", uuid::Uuid::new_v4().simple());
    let exec = match SurrealDbExecutor::connect(&url, NS, &db_name, "root", "root").await {
        Ok(exec) => exec,
        Err(err) => {
            if std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1") {
                panic!("IBIS_LIVE_REQUIRED=1 but SurrealDB is unreachable: {err}");
            }
            eprintln!("live: SurrealDB not reachable ({err}), skipping");
            return None;
        }
    };
    let exec = Arc::new(exec) as Arc<dyn Executor>;
    schema::init_schema_with_dimension(exec.as_ref(), DIM)
        .await
        .expect("init schema");
    Some((exec, db_name))
}

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

async fn scalar(exec: &dyn Executor, sql: &str) -> f64 {
    let outcome = exec.execute(sql).await.expect("scalar");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&values)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "value")))
        .unwrap_or(0.0)
}

async fn count_table(exec: &dyn Executor, table: &str) -> f64 {
    scalar(
        exec,
        &format!("SELECT count() AS value FROM {table} GROUP ALL;"),
    )
    .await
}

async fn seed_metric(exec: &dyn Executor, name: &str, value: f64, age: &str) {
    exec.execute(&format!(
        "CREATE metric_sample SET name = '{name}', value = {value}, \
         unit = 'count', scope = 'global', sampled_at = time::now() - {age};"
    ))
    .await
    .expect("seed metric");
}

struct AdviceSeed<'a> {
    key: &'a str,
    rule: &'a str,
    status: &'a str,
    applied_age: Option<&'a str>,
    /// Keeps a recent applied row out of the 90-day terminal prune; the old
    /// terminal rows use `91d`.
    updated_age: &'a str,
    stage: Option<&'a str>,
    metric: &'a str,
    before: f64,
}

async fn seed_advice(exec: &dyn Executor, seed: AdviceSeed<'_>) {
    let AdviceSeed {
        key,
        rule,
        status,
        applied_age,
        updated_age,
        stage,
        metric,
        before,
    } = seed;
    let applied = applied_age
        .map(|age| format!("applied_at = time::now() - {age},"))
        .unwrap_or_default();
    let stage = stage
        .map(|stage| format!("stage: '{stage}',"))
        .unwrap_or_default();
    exec.execute(&format!(
        "CREATE health_advice SET rule = '{rule}', severity = 'warn', status = '{status}', \
         scope = 'global', dedupe_key = '{key}', \
         evidence = {{ '{metric}': {before} }}, message = 'test advice', \
         outcome = {{ metric: '{metric}', before: {before}, after: {before}, delta: 0.0, \
         verdict: 'unknown', applied_by: 'manual', {stage} }}, \
         created_at = time::now() - {updated_age}, updated_at = time::now() - {updated_age}, \
         {applied} expires_at = time::now() + 7d;"
    ))
    .await
    .expect("seed advice");
}

#[tokio::test]
async fn daily_rollup_computes_deltas_prunes_and_measures_outcomes_once() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };

    // Storage: 30d baseline 1.0M, 7d baseline 1.2M, 25h 1.4M, 2h 1.5M.
    seed_metric(&*exec, "storage.db.bytes", 1_000_000.0, "29d").await;
    seed_metric(&*exec, "storage.db.bytes", 1_200_000.0, "6d").await;
    seed_metric(&*exec, "storage.db.bytes", 1_400_000.0, "25h").await;
    seed_metric(&*exec, "storage.db.bytes", 1_500_000.0, "2h").await;
    // Memory: before 100, +1d 80, today 70.
    seed_metric(&*exec, "memory.current.count", 100.0, "2d").await;
    seed_metric(&*exec, "memory.current.count", 80.0, "25h").await;
    seed_metric(&*exec, "memory.current.count", 70.0, "2h").await;
    // Today latency: p50 30, p95 48 (linear interpolation).
    for (value, age) in [
        (10.0, "3h"),
        (20.0, "2h"),
        (30.0, "1h"),
        (40.0, "30m"),
        (50.0, "10m"),
    ] {
        seed_metric(&*exec, "runtime.db.latency_ms", value, age).await;
    }
    // Expired metric sample (retention 30d).
    seed_metric(&*exec, "storage.log.bytes", 1.0, "31d").await;

    // Snapshots: one outside 7d, one inside.
    exec.execute(
        "CREATE health_snapshot SET schema_version = 1, generated_at = time::now() - 8d, \
         scope = 'global', status = 'ok', version = '0.3.0', role = 'all', uptime_secs = 1, \
         payload = {}, warnings = [];",
    )
    .await
    .expect("old snapshot");
    exec.execute(
        "CREATE health_snapshot SET schema_version = 1, generated_at = time::now() - 2d, \
         scope = 'global', status = 'ok', version = '0.3.0', role = 'all', uptime_secs = 1, \
         payload = {}, warnings = [];",
    )
    .await
    .expect("fresh snapshot");

    // Applied advice for the 7d and 1d stages, plus an already-measured control.
    seed_advice(
        &*exec,
        AdviceSeed {
            key: KEY_STORAGE,
            rule: "storage_growth",
            status: "applied",
            applied_age: Some("8d"),
            updated_age: "8d",
            stage: None,
            metric: "storage.db.bytes",
            before: 1_200_000.0,
        },
    )
    .await;
    seed_advice(
        &*exec,
        AdviceSeed {
            key: KEY_REVIEW,
            rule: "review_backlog",
            status: "applied",
            applied_age: Some("2d"),
            updated_age: "2d",
            stage: None,
            metric: "memory.current.count",
            before: 100.0,
        },
    )
    .await;
    seed_advice(
        &*exec,
        AdviceSeed {
            key: KEY_TASK,
            rule: "task_stuck",
            status: "applied",
            applied_age: Some("8d"),
            updated_age: "8d",
            stage: Some("7d"),
            metric: "runtime.tasks.oldest_queued_secs",
            before: 1_800.0,
        },
    )
    .await;

    // Terminal rows outside the 90d retention, plus an old open row that must stay.
    seed_advice(
        &*exec,
        AdviceSeed {
            key: KEY_OLD_APPLIED,
            rule: "review_backlog",
            status: "applied",
            applied_age: Some("91d"),
            updated_age: "91d",
            stage: Some("7d"),
            metric: "memory.pending_review.count",
            before: 1.0,
        },
    )
    .await;
    seed_advice(
        &*exec,
        AdviceSeed {
            key: KEY_OLD_DISMISSED,
            rule: "review_backlog",
            status: "dismissed",
            applied_age: None,
            updated_age: "91d",
            stage: None,
            metric: "memory.pending_review.count",
            before: 1.0,
        },
    )
    .await;
    seed_advice(
        &*exec,
        AdviceSeed {
            key: KEY_OLD_OPEN,
            rule: "review_backlog",
            status: "open",
            applied_age: None,
            updated_age: "91d",
            stage: None,
            metric: "memory.pending_review.count",
            before: 1.0,
        },
    )
    .await;

    exec.execute(
        "UPSERT system:health SET health_state = { dry_run: false, rules: { \
         'storage_growth|global|': { active: true, confidence: 0.5 }, \
         'review_backlog|global|': { active: true, confidence: 0.5 }, \
         'task_stuck|global|': { active: true, confidence: 0.5 } } };",
    )
    .await
    .expect("seed health state");

    // The T2.3 export query on the live 4.0 store: closed name/scope filter,
    // ascending stable order and the unit derived from the metric name.
    let export = ibis_search::health::metric_samples(
        &*exec,
        &ibis_search::health::MetricQuery {
            name: Some(MetricName::StorageDbBytes),
            scope: Some(ibis_core::health::HealthScope::Global),
            project: None,
            since_secs: 30 * 86_400,
            limit: 10,
        },
    )
    .await
    .expect("metrics export");
    assert_eq!(export.len(), 4);
    assert!(export
        .iter()
        .all(|sample| sample.name == MetricName::StorageDbBytes
            && sample.scope == ibis_core::health::HealthScope::Global
            && sample.unit == ibis_core::health::MetricUnit::Bytes));
    assert!(export
        .windows(2)
        .all(|window| window[0].sampled_at <= window[1].sampled_at));

    let before_metrics = count_table(&*exec, "metric_sample").await;
    let before_snapshots = count_table(&*exec, "health_snapshot").await;
    let before_advice = count_table(&*exec, "health_advice").await;
    assert_eq!(before_metrics, 13.0);
    assert_eq!(before_snapshots, 2.0);
    assert_eq!(before_advice, 6.0);

    let outcome = rollup::run(&*exec, &Config::default(), chrono::Utc::now())
        .await
        .expect("rollup");
    assert_eq!(outcome.outcome_count, 2, "{outcome:?}");
    assert_eq!(outcome.confidence_updates, 2, "{outcome:?}");

    // Deltas and growth.
    let state = ibis_search::health::advice_state(&*exec)
        .await
        .expect("health state");
    let rollup = state.rollup.expect("rollup state");
    assert_eq!(rollup.window_days, 30);
    let storage = rollup
        .deltas
        .get(&MetricName::StorageDbBytes)
        .expect("storage delta");
    assert_eq!(storage.current, 1_500_000.0);
    assert_eq!(storage.d7, 1_200_000.0);
    assert_eq!(storage.d30, 1_000_000.0);
    assert!((storage.ratio_7d.unwrap() - 0.25).abs() < 1e-9);
    assert!((storage.ratio_30d.unwrap() - 0.5).abs() < 1e-9);
    assert!((rollup.growth_7d_ratio.unwrap() - 0.25).abs() < 1e-9);
    assert!((rollup.growth_30d_ratio.unwrap() - 0.5).abs() < 1e-9);
    let latency = rollup
        .metrics
        .get(&MetricName::RuntimeDbLatencyMs)
        .expect("latency stats");
    assert_eq!(latency.count, 5);
    assert_eq!(latency.p50, 30.0);
    assert!((latency.p95 - 48.0).abs() < 1e-9);
    for metric in [
        MetricName::StorageDbBytes,
        MetricName::MemoryCurrentCount,
        MetricName::RuntimeDbLatencyMs,
    ] {
        assert!(
            rollup.trend.contains_key(&metric),
            "trend missing {metric}: {:?}",
            rollup.trend.keys().collect::<Vec<_>>()
        );
    }

    // Prune: old rows gone, fresh rows remain.
    assert_eq!(
        count_table(&*exec, "metric_sample").await,
        before_metrics - 1.0,
        "31d sample pruned"
    );
    assert_eq!(
        count_table(&*exec, "health_snapshot").await,
        1.0,
        "8d snapshot pruned"
    );
    assert_eq!(
        count_table(&*exec, "health_advice").await,
        before_advice - 2.0,
        "terminal 91d advice pruned; old open row stays"
    );
    assert_eq!(
        scalar(
            &*exec,
            "SELECT count() AS value FROM health_advice WHERE dedupe_key = 'ffffffffffffffffffffffffffffffff' GROUP ALL;"
        )
        .await,
        1.0,
        "open advice is never pruned by status"
    );

    // Outcomes: storage worse at 7d, review improved at 1d, task control untouched.
    let storage_advice = ibis_search::health::get_advice(&*exec, KEY_STORAGE)
        .await
        .expect("read advice")
        .expect("storage advice");
    let storage_outcome = storage_advice.outcome.expect("storage outcome");
    assert_eq!(storage_outcome.verdict, OutcomeVerdict::Worse);
    assert_eq!(storage_outcome.stage.as_deref(), Some("7d"));
    assert_eq!(storage_outcome.after, 1_400_000.0);
    assert_eq!(storage_outcome.delta, 200_000.0);
    let measured_at = storage_outcome.measured_at.clone();
    assert!(measured_at.is_some());

    let review_advice = ibis_search::health::get_advice(&*exec, KEY_REVIEW)
        .await
        .expect("read advice")
        .expect("review advice");
    let review_outcome = review_advice.outcome.expect("review outcome");
    assert_eq!(review_outcome.verdict, OutcomeVerdict::Improved);
    assert_eq!(review_outcome.stage.as_deref(), Some("1d"));
    assert_eq!(review_outcome.after, 80.0);
    assert_eq!(review_outcome.delta, -20.0);

    let task_advice = ibis_search::health::get_advice(&*exec, KEY_TASK)
        .await
        .expect("read advice")
        .expect("task advice");
    let task_outcome = task_advice.outcome.expect("task outcome");
    assert_eq!(task_outcome.stage.as_deref(), Some("7d"));
    assert_eq!(task_outcome.measured_at, None);

    let rules = &state.rules;
    assert_eq!(
        rules
            .get("storage_growth|global|")
            .expect("storage rule")
            .confidence,
        0.4
    );
    assert_eq!(
        rules
            .get("review_backlog|global|")
            .expect("review rule")
            .confidence,
        0.55
    );
    assert_eq!(
        rules
            .get("task_stuck|global|")
            .expect("task rule")
            .confidence,
        0.5
    );

    // Idempotence: a second run changes no outcome, confidence or row count.
    let metrics_after = count_table(&*exec, "metric_sample").await;
    let snapshots_after = count_table(&*exec, "health_snapshot").await;
    let advices_after = count_table(&*exec, "health_advice").await;
    let second = rollup::run(&*exec, &Config::default(), chrono::Utc::now())
        .await
        .expect("second rollup");
    assert_eq!(second.outcome_count, 0, "{second:?}");
    assert_eq!(second.confidence_updates, 0, "{second:?}");
    assert_eq!(count_table(&*exec, "metric_sample").await, metrics_after);
    assert_eq!(
        count_table(&*exec, "health_snapshot").await,
        snapshots_after
    );
    assert_eq!(count_table(&*exec, "health_advice").await, advices_after);

    let storage_advice = ibis_search::health::get_advice(&*exec, KEY_STORAGE)
        .await
        .expect("read advice")
        .expect("storage advice");
    let storage_outcome = storage_advice.outcome.expect("storage outcome");
    assert_eq!(storage_outcome.verdict, OutcomeVerdict::Worse);
    assert_eq!(storage_outcome.measured_at, measured_at);
    let state_second = ibis_search::health::advice_state(&*exec)
        .await
        .expect("state");
    assert_eq!(
        state_second
            .rules
            .get("storage_growth|global|")
            .expect("storage rule")
            .confidence,
        0.4
    );
    assert_eq!(
        state_second
            .rules
            .get("review_backlog|global|")
            .expect("review rule")
            .confidence,
        0.55
    );

    // The health_state rollup is a bounded, content-free object.
    let rollup = state_second.rollup.expect("rollup state");
    let json = serde_json::to_string(&rollup).expect("rollup json");
    assert!(!json.contains("query"));
    assert!(!json.contains("content"));

    drop_scratch(&*exec, &db_name).await;
}
