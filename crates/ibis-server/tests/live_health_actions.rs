//! WQ-14 T2.1 - live `auto_safe` executor on SurrealDB 4.0.0.
//!
//! Scratch sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). Skips gracefully when unreachable unless `IBIS_LIVE_REQUIRED=1`.
//! Every test uses a fresh database and drops it at the end.

use std::sync::{Arc, Mutex};

use ibis_core::config::Config;
use ibis_core::health::{HealthActionKind, MetricName, OutcomeVerdict};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_search::rows;
use ibis_server::health::actions::{
    ActionDisposition, ActionReason, ActionReport, AutoSafeExecutor, AutoSafeOutcome, IngestSink,
};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 768;

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t21_actions_{}", uuid::Uuid::new_v4().simple());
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

async fn string(exec: &dyn Executor, sql: &str) -> String {
    let outcome = exec.execute(sql).await.expect("string");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&values)
        .first()
        .map(|row| rows::scalar_string(rows::field(row, "value")))
        .unwrap_or_default()
}

async fn count_table(exec: &dyn Executor, table: &str) -> f64 {
    scalar(
        exec,
        &format!("SELECT count() AS value FROM {table} GROUP ALL;"),
    )
    .await
}

async fn count_where(exec: &dyn Executor, sql: &str) -> f64 {
    scalar(exec, sql).await
}

async fn seed_advice(
    exec: &dyn Executor,
    rule: &str,
    action: &str,
    dedupe_key: &str,
    project: Option<&str>,
    evidence: &str,
) {
    let (scope, project_clause) = match project {
        Some(project) => ("project", format!("project = '{project}', ")),
        None => ("global", String::new()),
    };
    exec.execute(&format!(
        "CREATE health_advice SET rule = '{rule}', severity = 'warn', status = 'open', \
         scope = '{scope}', {project_clause} dedupe_key = '{dedupe_key}', \
         evidence = {evidence}, message = 'test advice', \
         action = {{ kind: '{action}', args: {{}} }}, \
         created_at = time::now(), updated_at = time::now(), \
         expires_at = time::now() + 7d;"
    ))
    .await
    .expect("seed advice");
}

async fn seed_state(exec: &dyn Executor, keys: &[&str]) {
    let mut rules = String::new();
    for key in keys {
        rules.push_str(&format!("'{key}': {{ active: true, confidence: 1.0 }}, "));
    }
    exec.execute(&format!(
        "UPSERT system:health SET health_state = {{ dry_run: false, rules: {{ {rules} }} }};"
    ))
    .await
    .expect("seed health state");
}

fn report_for(outcome: &AutoSafeOutcome, action: HealthActionKind) -> &ActionReport {
    outcome
        .reports
        .iter()
        .find(|report| report.action == action)
        .unwrap_or_else(|| panic!("missing report for {action:?}: {:?}", outcome.reports))
}

#[derive(Default)]
struct RecordingSink {
    calls: Mutex<Vec<String>>,
}

impl RecordingSink {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl IngestSink for RecordingSink {
    fn enqueue(&self, project: &str) -> Result<(), ActionReason> {
        self.calls.lock().unwrap().push(project.to_string());
        Ok(())
    }
}

async fn seed_old_and_fresh_rows(exec: &dyn Executor) {
    for (key, age) in [("t21-old-emb", "- 40d"), ("t21-fresh-emb", "")] {
        exec.execute(&format!(
            "CREATE embedding_cache SET key = '{key}', model = 'm', dim = 1, \
             embedding = [0.1], created_at = time::now() {age};"
        ))
        .await
        .expect("embedding cache");
    }
    for (key, age) in [("t21-old-llm", "- 40d"), ("t21-fresh-llm", "")] {
        exec.execute(&format!(
            "CREATE llm_response_cache SET key = '{key}', response = 'r', \
             finish_reason = 'STOP', created_at = time::now() {age};"
        ))
        .await
        .expect("response cache");
    }
    for (label, age) in [("old", "- 100d"), ("fresh", "")] {
        exec.execute(&format!(
            "CREATE memory_access SET memory = memory:⟨t21{label}⟩, channel = 'test', \
             accessed_at = time::now() {age};"
        ))
        .await
        .expect("memory access");
    }
    for (_label, age) in [("old", "- 40d"), ("fresh", "")] {
        exec.execute(&format!(
            "CREATE metric_sample SET name = 'storage.db.bytes', value = 1.0, \
             unit = 'bytes', scope = 'global', sampled_at = time::now() {age};"
        ))
        .await
        .expect("metric sample");
    }
    for (_label, age) in [("old", "- 10d"), ("fresh", "")] {
        exec.execute(&format!(
            "CREATE health_snapshot SET schema_version = 1, scope = 'global', \
             status = 'ok', version = '0.3.0', role = 'all', uptime_secs = 1, \
             payload = {{}}, generated_at = time::now() {age};"
        ))
        .await
        .expect("health snapshot");
    }
}

async fn seed_expired_task(exec: &dyn Executor, cancel_requested: bool, recoveries: u32) {
    exec.execute(&format!(
        "CREATE task SET kind = 'memory_consolidate', status = 'running', \
         project = 't21', lease_owner = 'dead-owner', lease_epoch = 1, \
         lease_expires_at = time::now() - 1h, recoveries = {recoveries}, \
         cancel_requested = {cancel_requested};"
    ))
    .await
    .expect("task");
}

#[tokio::test]
async fn auto_safe_prunes_requeues_and_writes_audit_idempotently() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let cfg = Config::default();
    seed_old_and_fresh_rows(&*exec).await;
    seed_expired_task(&*exec, false, 0).await;
    seed_advice(
        &*exec,
        "storage_growth",
        "prune_expired_caches",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        None,
        "{}",
    )
    .await;
    seed_advice(
        &*exec,
        "storage_growth",
        "prune_access_log",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        None,
        "{}",
    )
    .await;
    seed_advice(
        &*exec,
        "storage_growth",
        "prune_health_samples",
        "cccccccccccccccccccccccccccccccc",
        None,
        "{}",
    )
    .await;
    seed_advice(
        &*exec,
        "task_stuck",
        "requeue_expired_tasks",
        "dddddddddddddddddddddddddddddddd",
        None,
        "{}",
    )
    .await;
    seed_state(&*exec, &["storage_growth|global|", "task_stuck|global|"]).await;

    let executor = AutoSafeExecutor::new();
    let first = executor.run_once(&*exec, &cfg, None).await;
    assert_eq!(first.reports.len(), 4, "{:?}", first.reports);
    let requeue = report_for(&first, HealthActionKind::RequeueExpiredTasks);
    assert_eq!(requeue.disposition, ActionDisposition::Applied);
    assert_eq!(requeue.rows, 1);
    let caches = report_for(&first, HealthActionKind::PruneExpiredCaches);
    assert_eq!(caches.disposition, ActionDisposition::Applied);
    assert_eq!(caches.rows, 2, "one expired row per cache table");
    let access = report_for(&first, HealthActionKind::PruneAccessLog);
    assert_eq!(access.disposition, ActionDisposition::Applied);
    assert_eq!(access.rows, 1);
    let samples = report_for(&first, HealthActionKind::PruneHealthSamples);
    assert_eq!(samples.disposition, ActionDisposition::Applied);
    assert_eq!(samples.rows, 2, "one old sample + one old snapshot");

    assert_eq!(
        string(
            &*exec,
            "SELECT status AS value FROM task WHERE kind = 'memory_consolidate' LIMIT 1;"
        )
        .await,
        "queued"
    );
    assert_eq!(
        scalar(
            &*exec,
            "SELECT recoveries AS value FROM task WHERE kind = 'memory_consolidate' LIMIT 1;"
        )
        .await,
        1.0
    );
    assert_eq!(
        count_where(
            &*exec,
            "SELECT count() AS value FROM task WHERE kind = 'memory_consolidate' \
             AND lease_owner = NONE AND lease_expires_at = NONE GROUP ALL;"
        )
        .await,
        1.0
    );

    assert_eq!(
        count_where(
            &*exec,
            "SELECT count() AS value FROM embedding_cache WHERE key = 't21-old-emb' GROUP ALL;"
        )
        .await,
        0.0
    );
    assert_eq!(
        count_where(
            &*exec,
            "SELECT count() AS value FROM embedding_cache WHERE key = 't21-fresh-emb' GROUP ALL;"
        )
        .await,
        1.0
    );
    assert_eq!(
        count_where(
            &*exec,
            "SELECT count() AS value FROM llm_response_cache WHERE key = 't21-old-llm' GROUP ALL;"
        )
        .await,
        0.0
    );
    assert_eq!(
        count_where(
            &*exec,
            "SELECT count() AS value FROM llm_response_cache WHERE key = 't21-fresh-llm' GROUP ALL;"
        )
        .await,
        1.0
    );
    assert_eq!(
        count_where(
            &*exec,
            "SELECT count() AS value FROM memory_access WHERE memory = memory:⟨t21old⟩ GROUP ALL;"
        )
        .await,
        0.0
    );
    assert_eq!(
        count_where(
            &*exec,
            "SELECT count() AS value FROM memory_access WHERE memory = memory:⟨t21fresh⟩ GROUP ALL;"
        )
        .await,
        1.0
    );
    assert_eq!(
        count_where(
            &*exec,
            "SELECT count() AS value FROM metric_sample WHERE value = 1.0 \
             AND sampled_at < time::now() - 30d GROUP ALL;"
        )
        .await,
        0.0
    );
    assert_eq!(
        count_where(
            &*exec,
            "SELECT count() AS value FROM health_snapshot WHERE generated_at < \
             time::now() - 7d GROUP ALL;"
        )
        .await,
        0.0
    );
    assert_eq!(count_table(&*exec, "metric_sample").await, 1.0);
    assert_eq!(count_table(&*exec, "health_snapshot").await, 1.0);

    for key in [
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "cccccccccccccccccccccccccccccccc",
        "dddddddddddddddddddddddddddddddd",
    ] {
        assert_eq!(
            string(
                &*exec,
                &format!("SELECT status AS value FROM health_advice WHERE dedupe_key = '{key}';")
            )
            .await,
            "applied",
            "advice {key} must be applied"
        );
        assert_eq!(
            string(
                &*exec,
                &format!(
                    "SELECT outcome.applied_by AS value FROM health_advice WHERE dedupe_key = '{key}';"
                )
            )
            .await,
            "auto_safe"
        );
        assert!(
            scalar(
                &*exec,
                &format!(
                    "SELECT outcome.delta AS value FROM health_advice WHERE dedupe_key = '{key}';"
                )
            )
            .await
                < 0.0,
            "advice {key} must have a negative delta"
        );
    }
    assert_eq!(count_table(&*exec, "health_advice").await, 4.0);

    let applied_at: Vec<String> = {
        let mut values = Vec::new();
        for key in [
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "cccccccccccccccccccccccccccccccc",
            "dddddddddddddddddddddddddddddddd",
        ] {
            values.push(
                string(
                    &*exec,
                    &format!(
                        "SELECT applied_at AS value FROM health_advice WHERE dedupe_key = '{key}';"
                    ),
                )
                .await,
            );
        }
        values
    };

    // Second run on the same state: no open advice, no writes, no duplicates.
    let second = executor.run_once(&*exec, &cfg, None).await;
    assert!(second.reports.is_empty(), "{:?}", second.reports);
    assert_eq!(count_table(&*exec, "health_advice").await, 4.0);
    assert_eq!(
        string(
            &*exec,
            "SELECT status AS value FROM task WHERE kind = 'memory_consolidate' LIMIT 1;"
        )
        .await,
        "queued"
    );
    assert_eq!(
        scalar(
            &*exec,
            "SELECT recoveries AS value FROM task WHERE kind = 'memory_consolidate' LIMIT 1;"
        )
        .await,
        1.0
    );
    for (index, key) in [
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "cccccccccccccccccccccccccccccccc",
        "dddddddddddddddddddddddddddddddd",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            string(
                &*exec,
                &format!(
                    "SELECT applied_at AS value FROM health_advice WHERE dedupe_key = '{key}';"
                )
            )
            .await,
            applied_at[index],
            "applied_at must not change on the second run"
        );
    }

    drop_scratch(&*exec, &db_name).await;
}

#[tokio::test]
async fn requeue_skips_cancel_requested_and_out_of_budget() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let cfg = Config::default();
    seed_expired_task(&*exec, true, 0).await;
    seed_expired_task(&*exec, false, 3).await;
    seed_advice(
        &*exec,
        "task_stuck",
        "requeue_expired_tasks",
        "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        None,
        "{}",
    )
    .await;
    seed_state(&*exec, &["task_stuck|global|"]).await;

    let outcome = AutoSafeExecutor::new().run_once(&*exec, &cfg, None).await;
    assert_eq!(outcome.reports.len(), 1, "{:?}", outcome.reports);
    assert_eq!(outcome.reports[0].disposition, ActionDisposition::Skipped);
    assert_eq!(outcome.reports[0].reason, Some(ActionReason::NotDue));
    assert_eq!(
        count_where(
            &*exec,
            "SELECT count() AS value FROM task WHERE status = 'running' GROUP ALL;"
        )
        .await,
        2.0
    );
    assert_eq!(
        string(
            &*exec,
            "SELECT status AS value FROM health_advice \
             WHERE dedupe_key = 'eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee';"
        )
        .await,
        "open"
    );

    drop_scratch(&*exec, &db_name).await;
}

#[tokio::test]
async fn dry_run_and_kill_switches_leave_rows_untouched() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    exec.execute(
        "CREATE embedding_cache SET key = 't21-old-emb', model = 'm', dim = 1, \
         embedding = [0.1], created_at = time::now() - 40d;",
    )
    .await
    .expect("old cache");
    seed_advice(
        &*exec,
        "storage_growth",
        "prune_expired_caches",
        "ffffffffffffffffffffffffffffffff",
        None,
        "{}",
    )
    .await;
    seed_state(&*exec, &["storage_growth|global|"]).await;

    let mut cfg = Config::default();
    cfg.health.enabled = false;
    let outcome = AutoSafeExecutor::new().run_once(&*exec, &cfg, None).await;
    assert!(outcome.reports.is_empty());
    assert_eq!(count_table(&*exec, "embedding_cache").await, 1.0);

    cfg = Config::default();
    cfg.health.advice.mode = "off".to_string();
    let outcome = AutoSafeExecutor::new().run_once(&*exec, &cfg, None).await;
    assert!(outcome.reports.is_empty());
    assert_eq!(count_table(&*exec, "embedding_cache").await, 1.0);

    cfg = Config::default();
    cfg.health.advice.mode = "advise".to_string();
    let outcome = AutoSafeExecutor::new().run_once(&*exec, &cfg, None).await;
    assert!(outcome.reports.is_empty());
    assert_eq!(count_table(&*exec, "embedding_cache").await, 1.0);

    cfg = Config::default();
    cfg.health.advice.dry_run = true;
    let outcome = AutoSafeExecutor::new().run_once(&*exec, &cfg, None).await;
    assert_eq!(outcome.reports.len(), 1, "{:?}", outcome.reports);
    assert_eq!(outcome.reports[0].disposition, ActionDisposition::DryRun);
    assert_eq!(outcome.reports[0].rows, 1);
    assert_eq!(count_table(&*exec, "embedding_cache").await, 1.0);
    assert_eq!(
        string(
            &*exec,
            "SELECT status AS value FROM health_advice \
             WHERE dedupe_key = 'ffffffffffffffffffffffffffffffff';"
        )
        .await,
        "open"
    );
    assert_eq!(
        count_where(
            &*exec,
            "SELECT count() AS value FROM health_advice WHERE applied_at != NONE GROUP ALL;"
        )
        .await,
        0.0
    );

    drop_scratch(&*exec, &db_name).await;
}

#[tokio::test]
async fn incremental_ingest_is_one_repo_per_tick_with_daily_cap() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let mut cfg = Config::default();
    cfg.health.advice.auto_ingest_max_per_day = 1;
    exec.execute(
        "CREATE health_advice SET rule = 'stale_index', severity = 'warn', status = 'open', \
         scope = 'project', project = 'alpha', dedupe_key = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', \
         evidence = { 'git.ingest_lag_commits': 38.0 }, message = 'alpha stale', \
         action = { kind: 'incremental_ingest', args: {} }, \
         created_at = time::now() - 1m, updated_at = time::now() - 1m, \
         expires_at = time::now() + 7d;",
    )
    .await
    .expect("alpha advice");
    seed_advice(
        &*exec,
        "stale_index",
        "incremental_ingest",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        Some("beta"),
        "{ 'git.ingest_lag_commits': 12.0 }",
    )
    .await;
    seed_state(
        &*exec,
        &["stale_index|project|alpha", "stale_index|project|beta"],
    )
    .await;

    let sink = RecordingSink::default();
    let executor = AutoSafeExecutor::new();
    let first = executor.run_once(&*exec, &cfg, Some(&sink)).await;
    assert_eq!(first.reports.len(), 2, "{:?}", first.reports);
    let alpha = first
        .reports
        .iter()
        .find(|report| report.project.as_deref() == Some("alpha"))
        .expect("alpha report");
    assert_eq!(alpha.disposition, ActionDisposition::Applied);
    assert_eq!(alpha.verdict, OutcomeVerdict::Unknown);
    let beta = first
        .reports
        .iter()
        .find(|report| report.project.as_deref() == Some("beta"))
        .expect("beta report");
    assert_eq!(beta.disposition, ActionDisposition::Deferred);
    assert_eq!(beta.reason, Some(ActionReason::OneRepoPerTick));
    assert_eq!(sink.calls(), vec!["alpha".to_string()]);

    assert_eq!(
        string(
            &*exec,
            "SELECT outcome.metric AS value FROM health_advice \
             WHERE dedupe_key = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';"
        )
        .await,
        MetricName::GitIngestLagCommits.as_str()
    );
    assert_eq!(
        string(
            &*exec,
            "SELECT outcome.applied_by AS value FROM health_advice \
             WHERE dedupe_key = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';"
        )
        .await,
        "auto_safe"
    );
    assert_eq!(
        string(
            &*exec,
            "SELECT status AS value FROM health_advice \
             WHERE dedupe_key = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb';"
        )
        .await,
        "open"
    );

    let second = executor.run_once(&*exec, &cfg, Some(&sink)).await;
    assert_eq!(second.reports.len(), 1, "{:?}", second.reports);
    assert_eq!(second.reports[0].disposition, ActionDisposition::Skipped);
    assert_eq!(second.reports[0].reason, Some(ActionReason::DailyCap));
    assert_eq!(sink.calls(), vec!["alpha".to_string()]);

    drop_scratch(&*exec, &db_name).await;
}
