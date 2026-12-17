//! WQ-14 T1.5 - live advice engine, lifecycle, notifications and surfaces.
//!
//! Live SurrealDB 4.0 sidecar: `IBIS_SPIKE_SURREAL_URL` (default
//! `ws://127.0.0.1:38000`, root/root). Skips gracefully when unreachable
//! unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use futures::FutureExt;
use ibis_ai::Client;
use ibis_core::config::Config;
use ibis_core::health::{
    HealthAdviceMode, HealthOutcome, HealthScope, HealthSection, HealthSnapshot, HealthStatus,
    MetricName, MetricSample, OutcomeVerdict,
};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_search::rows;
use ibis_server::assembly;
use ibis_server::health::{advice, notify};
use ibis_server::resources::{self, ResourceSubscriptions};
use ibis_server::state::AppState;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 768;

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t15_advice_{}", uuid::Uuid::new_v4().simple());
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
    scalar(
        exec,
        &format!("SELECT count() AS value FROM {table} GROUP ALL;"),
    )
    .await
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

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn review_snapshot() -> HealthSnapshot {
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
        MetricSample::new(
            MetricName::MemoryPendingReviewCount,
            63.0,
            "2026-12-01T10:00:00Z",
        ),
    );
    snapshot.push(
        HealthSection::Memory,
        MetricSample::new(
            MetricName::MemoryPendingReviewOldestDays,
            21.0,
            "2026-12-01T10:00:00Z",
        ),
    );
    snapshot
}

#[tokio::test]
async fn advice_engine_upserts_deterministically_and_second_evaluation_does_not_duplicate() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let cfg = Config::default();
    assert_eq!(
        cfg.health.advice.resolved_mode().0,
        HealthAdviceMode::AutoSafe
    );

    let first = advice::evaluate_and_persist(&*exec, &cfg.health, &review_snapshot())
        .await
        .expect("first evaluation");
    assert_eq!(first.created.len(), 1, "{first:?}");
    assert_eq!(first.created[0].rule.as_str(), "review_backlog");
    assert_eq!(first.created[0].dedupe_key.len(), 32);
    assert_eq!(count(&*exec, "health_advice").await, 1.0);

    let rows = ibis_search::health::advice(&*exec, None, true, true, 5)
        .await
        .expect("read advice");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status.as_str(), "open");
    assert_eq!(
        rows[0].evidence.get(&MetricName::MemoryPendingReviewCount),
        Some(&63.0)
    );
    assert_eq!(
        rows[0]
            .action
            .as_ref()
            .and_then(|action| action.tool.as_deref()),
        Some("memory_review")
    );
    let created_at = rows[0].created_at.clone();
    let key = rows[0].dedupe_key.clone();

    let state = ibis_search::health::advice_state(&*exec)
        .await
        .expect("state");
    let rule_state = state
        .rules
        .get("review_backlog|global|")
        .expect("review state");
    assert!(rule_state.active);
    assert_eq!(rule_state.last_value, Some(63.0));
    assert!(rule_state.last_fired_at.is_some());
    assert!(rule_state.cooldown_until.is_some());
    assert!(rule_state.window_start.is_some());
    assert_eq!(rule_state.confidence, 1.0);
    assert!(!state.dry_run);

    let mut second_snapshot = review_snapshot();
    second_snapshot.sections.clear();
    second_snapshot.push(
        HealthSection::Memory,
        MetricSample::new(
            MetricName::MemoryPendingReviewCount,
            64.0,
            "2026-12-01T10:01:00Z",
        ),
    );
    second_snapshot.push(
        HealthSection::Memory,
        MetricSample::new(
            MetricName::MemoryPendingReviewOldestDays,
            21.0,
            "2026-12-01T10:01:00Z",
        ),
    );
    let second = advice::evaluate_and_persist(&*exec, &cfg.health, &second_snapshot)
        .await
        .expect("second evaluation");
    assert!(second.created.is_empty(), "must not duplicate: {second:?}");
    assert_eq!(second.updated.len(), 1);
    assert_eq!(count(&*exec, "health_advice").await, 1.0);
    assert_eq!(
        string(
            &*exec,
            "SELECT dedupe_key AS value FROM health_advice LIMIT 1;"
        )
        .await,
        key
    );
    assert_eq!(
        string(
            &*exec,
            "SELECT created_at AS value FROM health_advice LIMIT 1;"
        )
        .await,
        created_at
    );
    let updated_rows = ibis_search::health::advice(&*exec, None, true, true, 5)
        .await
        .expect("read updated advice");
    assert_eq!(
        updated_rows[0]
            .evidence
            .get(&MetricName::MemoryPendingReviewCount),
        Some(&64.0)
    );
    let state = ibis_search::health::advice_state(&*exec)
        .await
        .expect("state after update");
    assert_eq!(
        state
            .rules
            .get("review_backlog|global|")
            .and_then(|state| state.last_value),
        Some(64.0)
    );

    drop_scratch(&*exec, &db_name).await;
}

async fn create_advice(exec: &dyn Executor, key: &str) {
    exec.execute(&format!(
        "CREATE health_advice SET rule = 'review_backlog', severity = 'warn', \
         status = 'open', scope = 'global', dedupe_key = '{key}', evidence = {{}}, \
         message = 'test advice', created_at = time::now(), updated_at = time::now(), \
         expires_at = time::now() + 1d;"
    ))
    .await
    .expect("create advice");
}

#[tokio::test]
async fn advice_mode_off_and_health_disabled_write_nothing() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let mut cfg = Config::default();
    cfg.health.advice.mode = "off".to_string();
    let outcome = advice::evaluate_and_persist(&*exec, &cfg.health, &review_snapshot())
        .await
        .expect("mode off");
    assert!(outcome.created.is_empty() && outcome.updated.is_empty());
    assert_eq!(count(&*exec, "health_advice").await, 0.0);
    assert_eq!(
        scalar(
            &*exec,
            "SELECT count() AS value FROM system:health GROUP ALL;"
        )
        .await,
        0.0
    );

    cfg.health.enabled = false;
    cfg.health.advice.mode = "auto_safe".to_string();
    let outcome = advice::evaluate_and_persist(&*exec, &cfg.health, &review_snapshot())
        .await
        .expect("health disabled");
    assert!(outcome.created.is_empty() && outcome.updated.is_empty());
    assert_eq!(count(&*exec, "health_advice").await, 0.0);
    assert_eq!(
        scalar(
            &*exec,
            "SELECT count() AS value FROM system:health GROUP ALL;"
        )
        .await,
        0.0
    );

    drop_scratch(&*exec, &db_name).await;
}

#[tokio::test]
async fn advice_lifecycle_and_expiry_work_on_live_rows() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let ack = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let dismiss = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let apply = "cccccccccccccccccccccccccccccccc";
    let expire = "dddddddddddddddddddddddddddddddd";
    let stale = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    for key in [ack, dismiss, apply, expire] {
        create_advice(&*exec, key).await;
    }
    exec.execute(&format!(
        "CREATE health_advice SET rule = 'review_backlog', severity = 'warn', \
         status = 'open', scope = 'global', dedupe_key = '{stale}', evidence = {{}}, \
         message = 'stale advice', created_at = time::now(), updated_at = time::now(), \
         expires_at = time::now() - 1d;"
    ))
    .await
    .expect("stale advice");

    assert!(advice::acknowledge(&*exec, ack).await.expect("ack"));
    assert_eq!(
        string(
            &*exec,
            &format!("SELECT status AS value FROM health_advice WHERE dedupe_key = '{ack}';")
        )
        .await,
        "acknowledged"
    );
    assert!(advice::dismiss(&*exec, dismiss).await.expect("dismiss"));
    assert_eq!(
        string(
            &*exec,
            &format!("SELECT status AS value FROM health_advice WHERE dedupe_key = '{dismiss}';")
        )
        .await,
        "dismissed"
    );

    let outcome = HealthOutcome {
        metric: MetricName::MemoryPendingReviewCount,
        before: 63.0,
        after: 12.0,
        delta: 0.0,
        verdict: OutcomeVerdict::Improved,
        applied_by: Some("tester".to_string()),
        stage: None,
        measured_at: None,
    };
    assert!(advice::apply(&*exec, apply, Some(outcome))
        .await
        .expect("apply"));
    assert_eq!(
        string(
            &*exec,
            &format!("SELECT status AS value FROM health_advice WHERE dedupe_key = '{apply}';")
        )
        .await,
        "applied"
    );
    assert_eq!(
        scalar(
            &*exec,
            &format!(
                "SELECT count() AS value FROM health_advice WHERE dedupe_key = '{apply}' \
                 AND applied_at != NONE GROUP ALL;"
            )
        )
        .await,
        1.0
    );
    assert_eq!(
        scalar(
            &*exec,
            &format!(
                "SELECT outcome.delta AS value FROM health_advice WHERE dedupe_key = '{apply}';"
            )
        )
        .await,
        -51.0
    );
    assert_eq!(
        string(
            &*exec,
            &format!(
                "SELECT outcome.applied_by AS value FROM health_advice WHERE dedupe_key = '{apply}';"
            )
        )
        .await,
        "tester"
    );

    assert!(advice::expire(&*exec, expire).await.expect("expire"));
    assert_eq!(
        string(
            &*exec,
            &format!("SELECT status AS value FROM health_advice WHERE dedupe_key = '{expire}';")
        )
        .await,
        "expired"
    );

    let expired = advice::expire_stale(&*exec).await.expect("expire stale");
    assert!(expired >= 1, "stale advice must expire, got {expired}");
    assert_eq!(
        string(
            &*exec,
            &format!("SELECT status AS value FROM health_advice WHERE dedupe_key = '{stale}';")
        )
        .await,
        "expired"
    );
    // Acknowledged rows are idempotent; a dismissed row is terminal.
    assert!(advice::acknowledge(&*exec, ack).await.expect("ack again"));
    assert!(!advice::acknowledge(&*exec, dismiss)
        .await
        .expect("terminal ack"));

    drop_scratch(&*exec, &db_name).await;
}

#[tokio::test]
async fn growth_delta_triggers_storage_growth_and_notifications_fire_once() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let cfg = Config::default();
    exec.execute(
        "CREATE metric_sample SET name = 'storage.db.bytes', value = 1000.0, \
         unit = 'bytes', scope = 'global', sampled_at = time::now() - 6d;",
    )
    .await
    .expect("old sample");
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
        MetricSample::new(MetricName::StorageDbBytes, 1300.0, "2026-12-01T10:00:00Z"),
    );
    advice::append_growth_delta(&*exec, &mut snapshot)
        .await
        .expect("growth delta");
    let growth = snapshot
        .section(HealthSection::Storage)
        .iter()
        .find(|sample| sample.name == MetricName::StorageDbGrowth7dRatio)
        .map(|sample| sample.value)
        .expect("growth sample");
    assert!((growth - 0.3).abs() < 1e-9, "growth={growth}");

    let outcome = advice::evaluate_and_persist(&*exec, &cfg.health, &snapshot)
        .await
        .expect("evaluation");
    assert_eq!(outcome.created.len(), 1, "{outcome:?}");
    assert_eq!(outcome.created[0].rule.as_str(), "storage_growth");
    assert_eq!(outcome.created[0].severity.as_str(), "warn");
    assert_eq!(
        outcome.created[0]
            .action
            .as_ref()
            .map(|action| action.kind.as_str()),
        Some("prune_expired_caches")
    );

    let subs = ResourceSubscriptions::default();
    let counter = Arc::new(AtomicUsize::new(0));
    let mut notifier = notify::HealthNotifier::default();
    // No subscribers: a no-op, and the 60 s budget is not consumed.
    notify::publish(&subs, &*exec, HealthStatus::Degraded, &mut notifier).await;
    assert_eq!(counter.load(Ordering::SeqCst), 0);

    let notify_counter = counter.clone();
    let callback: resources::NotifyFn = Arc::new(move |_uri: String| {
        let counter = notify_counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
        }
        .boxed()
    });
    subs.subscribe("ibis://health", 1, callback);
    notify::publish(&subs, &*exec, HealthStatus::Degraded, &mut notifier).await;
    assert_eq!(counter.load(Ordering::SeqCst), 1, "new warn advice fires");
    // Same advice/status: fire-once, no storm.
    notify::publish(&subs, &*exec, HealthStatus::Degraded, &mut notifier).await;
    assert_eq!(counter.load(Ordering::SeqCst), 1, "no duplicate fire");

    drop_scratch(&*exec, &db_name).await;
}

async fn test_state(exec: Arc<dyn Executor>) -> Arc<AppState> {
    let cfg = Arc::new(Config {
        port: 3030,
        runtime_mode: "server".into(),
        ..Default::default()
    });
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
        resource_subs: ResourceSubscriptions::default(),
        sampling: Arc::new(ibis_server::sampling::SamplingSessionRegistry::new()),
        tasks: Mutex::new(None),
        task_shutdown: CancellationToken::new(),
        tool_discovery: ibis_server::tool_discovery::ToolDiscovery::new(false),
    })
}

#[tokio::test]
async fn tool_resource_and_session_start_show_real_advice() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let cfg = Config::default();
    let snapshot = review_snapshot();
    let outcome = advice::evaluate_and_persist(&*exec, &cfg.health, &snapshot)
        .await
        .expect("evaluation");
    assert_eq!(outcome.created.len(), 1);
    ibis_server::health::collector::persist_snapshot(&*exec, &snapshot, true)
        .await
        .expect("persist snapshot");

    let state = test_state(exec.clone()).await;
    let mut args = serde_json::Map::new();
    args.insert("section".to_string(), Value::String("advice".into()));
    args.insert("format".to_string(), Value::String("json".into()));
    let result = ibis_server::health::surface::system_status(&state, &args)
        .await
        .expect("system_status");
    assert_ne!(result.is_error, Some(true));
    let text = match &result.content[0] {
        rmcp::model::ContentBlock::Text(text) => text.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    let payload: Value = serde_json::from_str(&text).expect("system_status JSON");
    let advice = payload["advice"].as_array().expect("advice array");
    assert!(
        !advice.is_empty(),
        "system_status advice must be real: {payload}"
    );
    assert_eq!(advice[0]["rule"], "review_backlog");
    assert!(advice[0]["message"]
        .as_str()
        .unwrap_or_default()
        .contains("63"));
    assert_eq!(advice[0]["action"]["tool"], "memory_review");

    let uri = resources::parse_uri("ibis://health").expect("health uri");
    let body = resources::read_parsed(
        &state,
        &ibis_search::ActorContext::LOCAL,
        &ibis_ticketing::AuthContext::default(),
        &uri,
    )
    .await
    .expect("read health resource");
    let resource_json: Value = serde_json::from_str(&body.content).expect("resource JSON");
    let resource_advice = resource_json["advice"]
        .as_array()
        .expect("resource advice array");
    assert!(
        !resource_advice.is_empty(),
        "resource advice must be real: {resource_json}"
    );
    assert_eq!(resource_advice[0]["rule"], "review_backlog");

    let service = ibis_search::search::SearchService::new(Some(exec.clone()), None);
    let session = service
        .load_session_context(&ibis_search::ActorContext::LOCAL, "", "", "", "")
        .await
        .expect("session context");
    let health = session.health.expect("session health block");
    assert_eq!(health.status, "degraded");
    assert!(!health.advice.is_empty(), "session advice must be real");
    assert_eq!(health.advice[0].rule, "review_backlog");
    assert_eq!(
        health.advice[0].action.as_deref(),
        Some("memory_review(action=list)")
    );

    // `health.advice.mode=off` is a surface kill switch: the persisted rows
    // stay, but the tool reports no advice and says why.
    let mut off = (*state.config()).clone();
    off.health.advice.mode = "off".to_string();
    *state.cfg.write().unwrap() = off;
    let result = ibis_server::health::surface::system_status(&state, &args)
        .await
        .expect("system_status mode off");
    let text = match &result.content[0] {
        rmcp::model::ContentBlock::Text(text) => text.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    let payload: Value = serde_json::from_str(&text).expect("system_status JSON");
    assert!(
        payload["advice"].as_array().unwrap().is_empty(),
        "mode=off must hide advice: {payload}"
    );
    assert!(payload["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning == "health.advice.mode=off: advice is disabled"));

    drop_scratch(&*exec, &db_name).await;
}
