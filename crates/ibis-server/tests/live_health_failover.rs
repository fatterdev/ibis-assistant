//! WQ-14 T3.1 - team-server failover for the `health` collector.
//!
//! Two `TopologyRuntime`s on one scratch 4.0.0 store with distinct owner ids:
//! A holds the `health` lease and collects; B does not own the duty, reads the
//! same persisted snapshot/advice and never writes. After A stops, B's runtime
//! is restarted (the production reacquire path: the topology resolves leases
//! at boot) and takes the released lease over, then continues collecting.
//!
//! Live SurrealDB 4.0 sidecar: `IBIS_SPIKE_SURREAL_URL` (default
//! `ws://127.0.0.1:38000`, root/root). Skips gracefully when unreachable
//! unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use ibis_ai::Client;
use ibis_core::config::Config;
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::runtime::HEALTH_DUTY;
use ibis_db::schema;
use ibis_db::value::Value as DbValue;
use ibis_search::rows;
use ibis_server::assembly;
use ibis_server::health::collector;
use ibis_server::resources;
use ibis_server::sampling;
use ibis_server::state::AppState;
use ibis_server::topology::TopologyRuntime;
use tokio_util::sync::CancellationToken;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 768;

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t31_failover_{}", uuid::Uuid::new_v4().simple());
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

async fn wait_for_count(exec: &dyn Executor, table: &str, minimum: f64, timeout: Duration) -> f64 {
    let deadline = Instant::now() + timeout;
    loop {
        let value = count(exec, table).await;
        if value >= minimum || Instant::now() >= deadline {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn leased_config() -> Config {
    let mut cfg = Config::default();
    cfg.runtime.role = "all".to_string();
    cfg.runtime.leases.enabled = true;
    cfg.runtime.leases.lease_secs = 10;
    cfg.runtime.leases.heartbeat_secs = 5;
    cfg.runtime.worker.duties = vec![HEALTH_DUTY.to_string()];
    cfg.health.light_secs = 1;
    cfg.health.full_secs = 3_600;
    cfg.health.rollup_secs = 3_600;
    cfg.health.query_timeout_ms = 2_000;
    cfg.health.advice.mode = "advise".to_string();
    cfg.health.notify.resource = false;
    cfg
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

async fn seed_pending(exec: &dyn Executor, count: usize) {
    for index in 0..count {
        let mut vars = Vars::new();
        vars.insert(
            "content".to_string(),
            DbValue::from_t(format!("failover pending review #{index}")),
        );
        exec.smart_query(
            "CREATE memory SET kind = 'fact', content = $content, status = 'current', \
             visibility = 'team', details = { review: 'pending' }, \
             created_at = time::now() - 20d;",
            vars,
        )
        .await
        .expect("seed pending memory");
    }
}

#[tokio::test]
async fn health_collector_is_single_writer_and_the_second_peer_takes_over() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    seed_pending(exec.as_ref(), 60).await;
    let cfg = leased_config();
    let state_a = test_state(exec.clone(), &cfg).await;
    let state_b = test_state(exec.clone(), &cfg).await;

    let shutdown_a = CancellationToken::new();
    let shutdown_b = CancellationToken::new();
    let a = TopologyRuntime::start_with_owner(
        &cfg,
        Some(exec.clone()),
        shutdown_a.clone(),
        Some("wq14t31-a".to_string()),
    )
    .await;
    let b = TopologyRuntime::start_with_owner(
        &cfg,
        Some(exec.clone()),
        shutdown_b.clone(),
        Some("wq14t31-b".to_string()),
    )
    .await;

    assert!(a.owns_duty(HEALTH_DUTY), "A holds the health lease");
    assert!(
        !b.owns_duty(HEALTH_DUTY),
        "B must not hold the health lease"
    );
    let token_a = a
        .worker_token(HEALTH_DUTY, &shutdown_a)
        .expect("A health token");
    assert!(
        b.worker_token(HEALTH_DUTY, &shutdown_b).is_none(),
        "B must not start a collector"
    );

    // A collects; B reads the same snapshot and advice.
    let handle_a = collector::start(&state_a, token_a.clone()).expect("A collector starts");
    let snapshots_a = wait_for_count(
        exec.as_ref(),
        "health_snapshot",
        2.0,
        Duration::from_secs(15),
    )
    .await;
    assert!(snapshots_a >= 2.0, "A wrote snapshots: {snapshots_a}");
    let advice_a =
        wait_for_count(exec.as_ref(), "health_advice", 1.0, Duration::from_secs(15)).await;
    assert!(advice_a >= 1.0, "A wrote advice: {advice_a}");

    let read_b = ibis_search::health::latest_snapshot(exec.as_ref(), None)
        .await
        .expect("B snapshot read")
        .expect("B sees A's snapshot");
    let advice_b = ibis_search::health::advice(exec.as_ref(), None, true, true, 10)
        .await
        .expect("B advice read");
    assert!(!advice_b.is_empty(), "B sees A's advice");

    // Stop A's collector through its duty token while A still owns the lease:
    // B has no collector, so the row count must stay flat.
    token_a.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), handle_a).await;
    let before_b = count(exec.as_ref(), "health_snapshot").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after_b = count(exec.as_ref(), "health_snapshot").await;
    assert_eq!(
        before_b, after_b,
        "B must not collect while A owns the health lease"
    );

    // A releases the lease; the live B runtime still has no token, so the
    // store stays flat until a runtime reacquires at boot.
    a.shutdown().await;
    let before_stop = count(exec.as_ref(), "health_snapshot").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after_stop = count(exec.as_ref(), "health_snapshot").await;
    assert_eq!(
        before_stop, after_stop,
        "the released lease does not start a collector in the live B runtime"
    );
    assert!(
        b.worker_token(HEALTH_DUTY, &shutdown_b).is_none(),
        "the live B runtime does not auto-acquire a released lease"
    );

    // The second peer restarts its topology (the production reacquire path),
    // takes the released lease over and continues collecting.
    b.shutdown().await;
    let shutdown_b2 = CancellationToken::new();
    let b2 = TopologyRuntime::start_with_owner(
        &cfg,
        Some(exec.clone()),
        shutdown_b2.clone(),
        Some("wq14t31-b".to_string()),
    )
    .await;
    assert!(
        b2.owns_duty(HEALTH_DUTY),
        "B2 takes the released health lease"
    );
    let token_b2 = b2
        .worker_token(HEALTH_DUTY, &shutdown_b2)
        .expect("B2 health token");
    let handle_b2 = collector::start(&state_b, token_b2).expect("B2 collector starts");
    let snapshots_b2 = wait_for_count(
        exec.as_ref(),
        "health_snapshot",
        before_stop + 2.0,
        Duration::from_secs(15),
    )
    .await;
    assert!(
        snapshots_b2 >= before_stop + 2.0,
        "B2 continued collecting: before={before_stop} after={snapshots_b2}"
    );
    let read_b2 = ibis_search::health::latest_snapshot(exec.as_ref(), None)
        .await
        .expect("B2 snapshot read")
        .expect("B2 sees its snapshot");
    assert!(
        read_b2.generated_at >= read_b.generated_at,
        "the latest snapshot advanced after takeover"
    );
    let advice_b2 = ibis_search::health::advice(exec.as_ref(), None, true, true, 10)
        .await
        .expect("B2 advice read");
    assert!(
        advice_b2.len() <= advice_b.len().max(1) + 1,
        "no advice storm on takeover: before={} after={}",
        advice_b.len(),
        advice_b2.len()
    );

    b2.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), handle_b2).await;
    drop_scratch(exec.as_ref(), &db_name).await;
}
