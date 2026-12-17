//! WQ-14 T3.1 - live rollback drill.
//!
//! One scratch 4.0.0 store, the real collector/advice/executor functions and
//! the real surfaces. Each lever records the row counts/ids before and after:
//!
//! - `health.enabled=false` -> no snapshot/metric/advice writes, surfaces
//!   disabled/empty, the collector is not started.
//! - `health.advice.mode=off` -> no advice, no action.
//! - `health.advice.mode=advise` -> advice, no action.
//! - `health.advice.dry_run=true` -> planned action logged, no mutation and no
//!   `applied` status.
//! - `health.advice.mode=auto_safe` + `dry_run=false` -> the whitelisted prune
//!   runs (positive control for the dry-run/off levers).
//! - `memory.dynamics.access_log.enabled=false` -> the T1.2 activity path writes
//!   no `memory_access` row.
//!
//! Live SurrealDB 4.0 sidecar: `IBIS_SPIKE_SURREAL_URL` (default
//! `ws://127.0.0.1:38000`, root/root). Skips gracefully when unreachable
//! unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::{Arc, Mutex, RwLock};

use ibis_ai::Client;
use ibis_core::config::{Config, MemoryDynamicsAccessLogConfig, MemoryDynamicsConfig};
use ibis_core::health::{
    HealthScope, HealthSection, HealthSnapshot, HealthStatus, MetricName, MetricSample,
};
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_db::value::Value as DbValue;
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::dynamics::DynamicsSettings;
use ibis_search::rows;
use ibis_search::{ActorContext, SearchService};
use ibis_server::assembly;
use ibis_server::health::{actions, advice, collector, surface};
use ibis_server::resources;
use ibis_server::sampling;
use ibis_server::state::AppState;
use tokio_util::sync::CancellationToken;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 768;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t31_rollback_{}", uuid::Uuid::new_v4().simple());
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

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn base_config() -> Config {
    let mut cfg = Config::default();
    cfg.health.enabled = true;
    cfg.health.advice.mode = "advise".to_string();
    cfg.health.advice.dry_run = false;
    cfg.health.notify.resource = false;
    cfg
}

fn storage_snapshot() -> HealthSnapshot {
    let mut snapshot = HealthSnapshot::new(
        HealthScope::Global,
        None,
        HealthStatus::Degraded,
        "0.3.0",
        "all",
        1,
    );
    snapshot.push(
        HealthSection::Storage,
        MetricSample::new(
            MetricName::StorageDbBytes,
            6.0 * GIB,
            "2026-11-30T10:00:00Z",
        ),
    );
    snapshot.push(
        HealthSection::Storage,
        MetricSample::new(
            MetricName::StorageDbGrowth7dRatio,
            0.30,
            "2026-11-30T10:00:00Z",
        ),
    );
    snapshot
}

async fn test_state(exec: Arc<dyn Executor>, cfg: &Config) -> Arc<AppState> {
    let cfg = Arc::new(cfg.clone());
    let db: Option<Arc<dyn Executor>> = Some(exec);
    let ticket = assembly::assemble_ticketing(db.clone()).await.0;
    let repopr = assembly::assemble_repopr(&ticket.config().clone());
    Arc::new(AppState {
        cfg: Arc::new(RwLock::new((*cfg).clone())),
        db: Arc::new(RwLock::new(db)),
        search: Arc::new(RwLock::new(Arc::new(
            ibis_search::search::SearchService::new(None, None),
        ))),
        ai: Arc::new(RwLock::new(Arc::new(Client::new(None, None, None)))),
        ticket,
        repopr,
        sessions: Mutex::new(std::collections::HashMap::new()),
        repo_ids: Arc::new(RwLock::new(std::collections::HashMap::new())),
        ingestion: Arc::new(ibis_ingest_dynamic::queue::ProjectIngestionManager::new(
            cfg.clone(),
            None,
        )),
        active_repos: vec![],
        db_process: Mutex::new(None),
        resource_subs: resources::ResourceSubscriptions::default(),
        sampling: Arc::new(sampling::SamplingSessionRegistry::new()),
        tasks: Mutex::new(None),
        task_shutdown: CancellationToken::new(),
        tool_discovery: ibis_server::tool_discovery::ToolDiscovery::new(false),
    })
}

fn set_config(state: &Arc<AppState>, cfg: &Config) {
    *state.cfg.write().unwrap() = cfg.clone();
}

async fn seed_cache_rows(exec: &dyn Executor) {
    for (key, age) in [("old-cache-row", "100d"), ("fresh-cache-row", "0d")] {
        let mut vars = Vars::new();
        vars.insert("key".to_string(), DbValue::from_t(key));
        vars.insert("embedding".to_string(), DbValue::from_t(vec![0.1f64]));
        exec.smart_query(
            &format!(
                "CREATE embedding_cache SET key = $key, model = 'test', dim = 1, \
                 embedding = $embedding, created_at = time::now() - {age};"
            ),
            vars,
        )
        .await
        .expect("seed cache");
    }
}

async fn cache_keys(exec: &dyn Executor) -> Vec<String> {
    let outcome = exec
        .execute("SELECT key FROM embedding_cache ORDER BY key;")
        .await
        .expect("cache keys");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&values)
        .into_iter()
        .map(|row| rows::scalar_string(rows::field(row, "key")))
        .collect()
}

async fn advice_rows(exec: &dyn Executor) -> Vec<ibis_core::health::HealthAdvice> {
    ibis_search::health::list_advice(
        exec,
        &ibis_search::health::AdviceQuery {
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .expect("advice list")
}

#[tokio::test]
async fn health_rollback_levers_are_config_only() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    seed_cache_rows(exec.as_ref()).await;
    let cfg = base_config();
    let state = test_state(exec.clone(), &cfg).await;

    // --- Lever 1: health.enabled=false -------------------------------------
    let mut off = cfg.clone();
    off.health.enabled = false;
    set_config(&state, &off);
    let snapshots_before = count(exec.as_ref(), "health_snapshot").await;
    let metrics_before = count(exec.as_ref(), "metric_sample").await;
    let advice_before = count(exec.as_ref(), "health_advice").await;
    let cache_before = cache_keys(exec.as_ref()).await;
    let token = CancellationToken::new();
    assert!(
        collector::start(&state, token).is_none(),
        "enabled=false must not start the collector"
    );
    assert!(
        collector::run_light_now(&state).await.is_err(),
        "enabled=false probe is an error and writes nothing"
    );
    let evaluation = advice::evaluate_and_persist(exec.as_ref(), &off.health, &storage_snapshot())
        .await
        .expect("disabled evaluation");
    assert!(evaluation.created.is_empty() && evaluation.updated.is_empty());
    let executor = actions::AutoSafeExecutor::default();
    let outcome = executor.run_once(exec.as_ref(), &off, None).await;
    assert!(!outcome.enabled && outcome.reports.is_empty());
    let report = surface::build_report(&state, None, surface::StatusSection::All, 10).await;
    assert_eq!(report.status, HealthStatus::Disabled);
    assert!(report.advice.is_empty());
    let liveness = surface::liveness(&state).await;
    assert_eq!(liveness.status, HealthStatus::Disabled);
    assert_eq!(
        count(exec.as_ref(), "health_snapshot").await,
        snapshots_before,
        "enabled=false wrote no snapshot"
    );
    assert_eq!(
        count(exec.as_ref(), "metric_sample").await,
        metrics_before,
        "enabled=false wrote no metric"
    );
    assert_eq!(
        count(exec.as_ref(), "health_advice").await,
        advice_before,
        "enabled=false wrote no advice"
    );
    assert_eq!(cache_keys(exec.as_ref()).await, cache_before);
    eprintln!(
        "lever enabled=false: snapshots={snapshots_before} metrics={metrics_before} \
         advice={advice_before} cache={cache_before:?} (unchanged)"
    );

    // --- Lever 2: health.advice.mode=off -----------------------------------
    let mut off_mode = cfg.clone();
    off_mode.health.advice.mode = "off".to_string();
    set_config(&state, &off_mode);
    let snapshot = storage_snapshot();
    collector::persist_snapshot(exec.as_ref(), &snapshot, true)
        .await
        .expect("persist snapshot with mode=off");
    let advice_before = count(exec.as_ref(), "health_advice").await;
    let evaluation = advice::evaluate_and_persist(exec.as_ref(), &off_mode.health, &snapshot)
        .await
        .expect("off evaluation");
    assert!(evaluation.created.is_empty() && evaluation.updated.is_empty());
    let outcome = executor.run_once(exec.as_ref(), &off_mode, None).await;
    assert!(outcome.reports.is_empty(), "mode=off executes nothing");
    assert_eq!(
        count(exec.as_ref(), "health_advice").await,
        advice_before,
        "mode=off wrote no advice"
    );
    assert_eq!(
        cache_keys(exec.as_ref()).await,
        cache_before,
        "mode=off mutated no cache"
    );
    let report = surface::build_report(&state, None, surface::StatusSection::All, 10).await;
    assert!(!report.advice_enabled);
    assert!(report.advice.is_empty());
    eprintln!("lever mode=off: advice={advice_before} cache={cache_before:?} (unchanged)");

    // --- Lever 3: health.advice.mode=advise --------------------------------
    let mut advise = cfg.clone();
    advise.health.advice.mode = "advise".to_string();
    set_config(&state, &advise);
    let advice_before = advice_rows(exec.as_ref()).await;
    let evaluation = advice::evaluate_and_persist(exec.as_ref(), &advise.health, &snapshot)
        .await
        .expect("advise evaluation");
    assert!(
        !evaluation.created.is_empty() || !evaluation.updated.is_empty(),
        "advise creates/updates advice"
    );
    let rows = advice_rows(exec.as_ref()).await;
    assert!(rows.iter().any(|row| row.rule.as_str() == "storage_growth"));
    let storage = rows
        .iter()
        .find(|row| row.rule.as_str() == "storage_growth")
        .expect("storage_growth row");
    assert!(
        storage.action.is_none(),
        "advise must not advertise an auto-safe action"
    );
    let outcome = executor.run_once(exec.as_ref(), &advise, None).await;
    assert!(
        outcome.reports.is_empty(),
        "advise executes nothing: {:?}",
        outcome.reports
    );
    assert_eq!(
        cache_keys(exec.as_ref()).await,
        cache_before,
        "advise mutated no cache"
    );
    eprintln!(
        "lever mode=advise: advice_before={} advice_after={} action={:?} cache={cache_before:?}",
        advice_before.len(),
        rows.len(),
        storage.action
    );

    // --- Lever 4: dry_run=true --------------------------------------------
    let mut dry = cfg.clone();
    dry.health.advice.mode = "auto_safe".to_string();
    dry.health.advice.dry_run = true;
    set_config(&state, &dry);
    advice::evaluate_and_persist(exec.as_ref(), &dry.health, &snapshot)
        .await
        .expect("dry-run evaluation");
    let rows_before_dry = advice_rows(exec.as_ref()).await;
    let storage = rows_before_dry
        .iter()
        .find(|row| row.rule.as_str() == "storage_growth")
        .expect("storage_growth row");
    assert!(storage.action.is_some(), "auto_safe advertises the action");
    assert_eq!(storage.status.as_str(), "open");
    let outcome = executor.run_once(exec.as_ref(), &dry, None).await;
    assert!(
        outcome.reports.iter().any(|report| report.disposition
            == actions::ActionDisposition::DryRun
            && report.rows > 0),
        "dry-run plans the prune: {:?}",
        outcome.reports
    );
    assert_eq!(
        cache_keys(exec.as_ref()).await,
        cache_before,
        "dry-run mutated no cache"
    );
    let rows_after_dry = advice_rows(exec.as_ref()).await;
    let storage = rows_after_dry
        .iter()
        .find(|row| row.rule.as_str() == "storage_growth")
        .expect("storage_growth row");
    assert_eq!(storage.status.as_str(), "open");
    assert!(storage.applied_at.is_none(), "dry-run must not apply");
    eprintln!(
        "lever dry_run=true: reports={:?} cache={cache_before:?} advice_status={} applied_at={:?}",
        outcome.reports,
        storage.status.as_str(),
        storage.applied_at
    );

    // --- Lever 5: auto_safe positive control ------------------------------
    let mut live = cfg.clone();
    live.health.advice.mode = "auto_safe".to_string();
    live.health.advice.dry_run = false;
    set_config(&state, &live);
    advice::evaluate_and_persist(exec.as_ref(), &live.health, &snapshot)
        .await
        .expect("auto_safe evaluation");
    // A fresh executor: the dry-run attempt cooldown is in-process (T2.1), so
    // the real dry-run -> auto_safe switch happens on a later collector
    // lifetime, not in the same 5-minute window.
    let live_executor = actions::AutoSafeExecutor::default();
    let outcome = live_executor.run_once(exec.as_ref(), &live, None).await;
    assert!(
        outcome
            .reports
            .iter()
            .any(|report| report.disposition == actions::ActionDisposition::Applied),
        "auto_safe applies the prune: {:?}",
        outcome.reports
    );
    let cache_after = cache_keys(exec.as_ref()).await;
    assert_eq!(cache_after, vec!["fresh-cache-row".to_string()]);
    let rows_after = advice_rows(exec.as_ref()).await;
    let storage = rows_after
        .iter()
        .find(|row| row.rule.as_str() == "storage_growth")
        .expect("storage_growth row");
    assert_eq!(storage.status.as_str(), "applied");
    assert!(storage.applied_at.is_some());
    assert_eq!(
        storage
            .outcome
            .as_ref()
            .and_then(|outcome| outcome.applied_by.as_deref()),
        Some("auto_safe")
    );
    eprintln!(
        "lever auto_safe: cache_after={cache_after:?} advice_status={} applied_at={:?}",
        storage.status.as_str(),
        storage.applied_at
    );

    // --- Lever 6: memory.dynamics.access_log.enabled=false ----------------
    let mut service = SearchService::new(Some(exec.clone()), None);
    service.dynamics = DynamicsSettings::from_config(&MemoryDynamicsConfig {
        enabled: true,
        mode: "shadow".to_string(),
        access_log: MemoryDynamicsAccessLogConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    });
    let mut params = AddMemoryParams {
        project_name: ibis_db::ids::new_repo_id(),
        kind: "fact".to_string(),
        title: "rollback access log".to_string(),
        content: "rollback access log body".to_string(),
        visibility: "team".to_string(),
        embedding: vec![0.1; DIM],
        ..Default::default()
    };
    let memory_id = service
        .add_memory(&ActorContext::LOCAL, &mut params)
        .await
        .expect("add memory");
    let access_before = count(exec.as_ref(), "memory_access").await;
    service
        .record_hit_activity(
            &ActorContext::LOCAL,
            "rollback query",
            "",
            "s1",
            &[(memory_id.clone(), 0.9)],
            "vector",
        )
        .await;
    assert_eq!(
        service.buffer.len().await,
        0,
        "access log disabled buffers nothing"
    );
    let flush = service
        .buffer
        .flush(exec.as_ref(), DIM)
        .await
        .expect("flush");
    assert_eq!(flush.accesses, 0);
    assert_eq!(
        count(exec.as_ref(), "memory_access").await,
        access_before,
        "access_log.enabled=false wrote no memory_access row"
    );

    // Positive control: the same path with enabled=true writes one row.
    let mut enabled = SearchService::new(Some(exec.clone()), None);
    enabled.dynamics = DynamicsSettings::from_config(&MemoryDynamicsConfig {
        enabled: true,
        mode: "shadow".to_string(),
        access_log: MemoryDynamicsAccessLogConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    });
    enabled
        .record_hit_activity(
            &ActorContext::LOCAL,
            "rollback query",
            "",
            "s1",
            &[(memory_id, 0.9)],
            "vector",
        )
        .await;
    let flush = enabled
        .buffer
        .flush(exec.as_ref(), DIM)
        .await
        .expect("flush");
    assert_eq!(flush.accesses, 1);
    assert_eq!(
        count(exec.as_ref(), "memory_access").await,
        access_before + 1.0,
        "enabled=true writes one memory_access row"
    );
    eprintln!(
        "lever access_log.enabled=false: access_before={access_before} after_disabled={access_before} \
         after_enabled={}",
        access_before + 1.0
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}
