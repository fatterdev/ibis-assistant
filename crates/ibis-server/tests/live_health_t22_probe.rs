//! WQ-14 T2.2 - live "Run probe now" path.
//!
//! Exercises `collector::run_light_now` (the Settings/HTTP probe handler core)
//! against a scratch SurrealDB 4.0 database: one bounded light probe, one
//! persisted `health_snapshot` + `metric_sample` series, then the report and
//! trend read paths. Skips gracefully when the DB is unreachable unless
//! `IBIS_LIVE_REQUIRED=1`.

use std::sync::{Arc, Mutex, RwLock};

use ibis_ai::Client;
use ibis_core::config::Config;
use ibis_core::health::MetricName;
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_search::rows;
use ibis_server::assembly;
use ibis_server::health::{collector, surface};
use ibis_server::resources;
use ibis_server::sampling;
use ibis_server::state::AppState;
use tokio_util::sync::CancellationToken;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 768;

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t22_probe_{}", uuid::Uuid::new_v4().simple());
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

async fn scalar(exec: &dyn Executor, sql: &str) -> f64 {
    let outcome = exec.execute(sql).await.expect("scalar");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&values)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "value")))
        .unwrap_or(0.0)
}

async fn state_with_db(db: Arc<dyn Executor>) -> Arc<AppState> {
    let cfg = Arc::new(Config::default());
    let ticket = assembly::assemble_ticketing(None).await.0;
    let repopr = assembly::assemble_repopr(&ticket.config().clone());
    Arc::new(AppState {
        cfg: Arc::new(RwLock::new((*cfg).clone())),
        db: Arc::new(RwLock::new(Some(db))),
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

#[tokio::test]
async fn run_probe_now_persists_a_light_snapshot_and_trend() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let state = state_with_db(exec.clone()).await;

    let snapshot = collector::run_light_now(&state).await.expect("light probe");
    assert!(
        matches!(
            snapshot.status,
            ibis_core::health::HealthStatus::Ok | ibis_core::health::HealthStatus::Degraded
        ),
        "{snapshot:?}"
    );
    assert!(
        snapshot
            .sections
            .values()
            .flatten()
            .any(|sample| sample.name == MetricName::RuntimeDbLatencyMs),
        "the light probe records the DB latency"
    );

    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT count() AS value FROM health_snapshot GROUP ALL;"
        )
        .await,
        1.0
    );
    assert!(
        scalar(
            exec.as_ref(),
            "SELECT count() AS value FROM metric_sample GROUP ALL;"
        )
        .await
            >= 1.0
    );

    let report = surface::build_report(&state, None, surface::StatusSection::All, 20).await;
    assert!(report.enabled, "{report:?}");
    assert!(report.advice_enabled, "{report:?}");
    assert_ne!(report.status, ibis_core::health::HealthStatus::Disabled);
    assert!(report.generated_at.len() >= 10);

    let series =
        ibis_search::health::metric_series(exec.as_ref(), MetricName::RuntimeDbLatencyMs, 7, 96)
            .await
            .expect("metric series");
    assert!(!series.is_empty(), "the probe persisted a metric sample");

    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}
