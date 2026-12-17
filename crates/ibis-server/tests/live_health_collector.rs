//! WQ-14 T1.3 - health schema, snapshot persistence and rollup retention.
//!
//! Live SurrealDB 4.0 sidecar: `IBIS_SPIKE_SURREAL_URL` (default
//! `ws://127.0.0.1:38000`, root/root). Skips gracefully when unreachable
//! unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::Arc;

use ibis_core::config::Config;
use ibis_core::health::{
    HealthScope, HealthSection, HealthSnapshot, HealthStatus, MetricLabelKey, MetricName,
    MetricSample,
};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_search::rows;

use ibis_server::health::collector;
use ibis_server::health::probe::{self, ProbeTarget};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 768;

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t13_health_{}", uuid::Uuid::new_v4().simple());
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

async fn count(exec: &dyn Executor, table: &str) -> f64 {
    let outcome = exec
        .execute(&format!("SELECT count() AS value FROM {table} GROUP ALL;"))
        .await
        .expect("count");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&values)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "value")))
        .unwrap_or(0.0)
}

async fn scalar(exec: &dyn Executor, sql: &str) -> f64 {
    let outcome = exec.execute(sql).await.expect("scalar");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&values)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "value")))
        .unwrap_or(0.0)
}

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

#[tokio::test]
async fn health_tables_persist_and_rollup_prunes_expired_rows() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };

    let mut snapshot = HealthSnapshot::new(
        HealthScope::Global,
        None,
        HealthStatus::Ok,
        "0.3.0",
        "all",
        42,
    );
    snapshot.push(
        HealthSection::Memory,
        MetricSample::new(MetricName::MemoryCurrentCount, 7.0, "2026-11-29T10:00:00Z")
            .with_project("ibis-assistant")
            .with_label(MetricLabelKey::Kind, "fact"),
    );
    snapshot.push(
        HealthSection::Storage,
        MetricSample::new(MetricName::StorageDbBytes, 1024.0, "2026-11-29T10:00:00Z"),
    );
    snapshot.warn("db latency high");

    collector::persist_snapshot(&*exec, &snapshot, true)
        .await
        .expect("persist snapshot");
    assert_eq!(count(&*exec, "health_snapshot").await, 1.0);
    assert_eq!(count(&*exec, "metric_sample").await, 2.0);
    assert!(
        scalar(
            &*exec,
            "SELECT count() AS value FROM system:health WHERE last_full_at != NONE GROUP ALL;"
        )
        .await
            >= 1.0,
        "last_full_at must be stamped"
    );
    assert_eq!(
        scalar(
            &*exec,
            "SELECT count() AS value FROM health_snapshot WHERE payload.sections.memory != NONE GROUP ALL;"
        )
        .await,
        1.0,
        "payload carries the memory section"
    );

    // An expired sample and snapshot must disappear on rollup; the fresh rows
    // must stay.
    exec.execute(
        "CREATE metric_sample SET name = 'storage.log.bytes', value = 1.0, \
         unit = 'bytes', scope = 'global', sampled_at = time::now() - 400d;",
    )
    .await
    .expect("old metric");
    exec.execute(
        "CREATE health_snapshot SET schema_version = 1, generated_at = time::now() - 400d, \
         scope = 'global', status = 'ok', version = '0.2.0', role = 'all', uptime_secs = 1, \
         payload = {}, warnings = [];",
    )
    .await
    .expect("old snapshot");
    assert_eq!(count(&*exec, "metric_sample").await, 3.0);
    assert_eq!(count(&*exec, "health_snapshot").await, 2.0);

    collector::rollup(&*exec, &Config::default())
        .await
        .expect("rollup");
    assert_eq!(
        count(&*exec, "metric_sample").await,
        2.0,
        "expired metric sample pruned"
    );
    assert_eq!(
        count(&*exec, "health_snapshot").await,
        1.0,
        "expired snapshot pruned"
    );
    assert!(
        scalar(
            &*exec,
            "SELECT count() AS value FROM system:health WHERE last_rollup_at != NONE GROUP ALL;"
        )
        .await
            >= 1.0,
        "last_rollup_at must be stamped"
    );

    drop_scratch(&*exec, &db_name).await;
}

#[tokio::test]
async fn health_reader_reads_the_latest_snapshot_and_advice() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let mut snapshot = HealthSnapshot::new(
        HealthScope::Global,
        None,
        HealthStatus::Degraded,
        "0.3.0",
        "all",
        42,
    );
    snapshot.push(
        HealthSection::Memory,
        MetricSample::new(
            MetricName::MemoryPendingReviewCount,
            63.0,
            "2026-11-30T10:00:00Z",
        )
        .with_project("ibis-assistant"),
    );
    snapshot.warn("db latency high");
    collector::persist_snapshot(&*exec, &snapshot, true)
        .await
        .expect("persist snapshot");
    exec.execute(
        "CREATE health_advice SET rule = 'review_backlog', severity = 'warn', \
         status = 'open', scope = 'global', dedupe_key = 't14-live-key', \
         evidence = { 'memory.pending_review.count': 63 }, \
         message = '63 pending, oldest 21d', \
         action = { kind: 'manual', tool: 'memory_review', args: { action: 'list' } }, \
         created_at = time::now(), updated_at = time::now();",
    )
    .await
    .expect("advice row");

    let latest = ibis_search::health::latest_snapshot(&*exec, None)
        .await
        .expect("read snapshot")
        .expect("snapshot present");
    assert_eq!(latest.status, HealthStatus::Degraded);
    assert_eq!(
        latest.section(HealthSection::Memory)[0].name,
        MetricName::MemoryPendingReviewCount
    );
    let advice = ibis_search::health::advice(&*exec, None, true, false, 5)
        .await
        .expect("read advice");
    assert_eq!(advice.len(), 1);
    assert_eq!(
        advice[0].rule,
        ibis_core::health::AdviceRuleId::ReviewBacklog
    );
    assert_eq!(
        advice[0]
            .evidence
            .get(&MetricName::MemoryPendingReviewCount),
        Some(&63.0)
    );
    assert_eq!(
        advice[0]
            .action
            .as_ref()
            .and_then(|action| action.tool.as_deref()),
        Some("memory_review")
    );

    // A project snapshot wins over the global fallback for the project read.
    let mut project_snapshot = HealthSnapshot::new(
        HealthScope::Project,
        Some("ibis-assistant".to_string()),
        HealthStatus::Ok,
        "0.3.0",
        "all",
        43,
    );
    project_snapshot.push(
        HealthSection::Memory,
        MetricSample::new(MetricName::MemoryCurrentCount, 7.0, "2026-11-30T10:01:00Z")
            .with_project("ibis-assistant"),
    );
    collector::persist_snapshot(&*exec, &project_snapshot, false)
        .await
        .expect("persist project snapshot");
    let project = ibis_search::health::latest_snapshot(&*exec, Some("ibis-assistant"))
        .await
        .expect("read project snapshot")
        .expect("project snapshot present");
    assert_eq!(project.scope, HealthScope::Project);
    assert_eq!(project.project.as_deref(), Some("ibis-assistant"));

    drop_scratch(&*exec, &db_name).await;
}

#[tokio::test]
async fn collector_light_uses_the_existing_connection_and_persists() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let cfg = Config::default();
    let target = ProbeTarget {
        url: std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string()),
        ns: NS.to_string(),
        db: db_name.clone(),
        user: "root".to_string(),
        pass: "root".to_string(),
        timeout_ms: 2_000,
    };
    let snapshot = probe::collect_light(&cfg, &target, Some(&*exec)).await;
    assert_ne!(
        snapshot.status,
        HealthStatus::Error,
        "{:?}",
        snapshot.warnings
    );
    assert!(
        snapshot
            .section(HealthSection::Runtime)
            .iter()
            .any(|sample| sample.name == MetricName::RuntimeDbLatencyMs),
        "light probe carries the DB latency"
    );
    collector::persist_snapshot(&*exec, &snapshot, false)
        .await
        .expect("persist light snapshot");
    assert_eq!(count(&*exec, "health_snapshot").await, 1.0);
    assert!(count(&*exec, "metric_sample").await >= 2.0);

    drop_scratch(&*exec, &db_name).await;
}
