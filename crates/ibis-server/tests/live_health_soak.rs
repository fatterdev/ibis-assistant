//! WQ-14 T3.1 - reproducible health collector soak.
//!
//! The default run is a bounded smoke (60 s); the T3.1 smoke uses
//! `IBIS_SOAK_SECS=600`, and the release soak uses `IBIS_SOAK_SECS=86400`.
//! The harness exercises the real collector loop (light/full/rollup), bounds
//! `metric_sample`/`health_snapshot` growth, checks there is no advice storm,
//! measures the light/full p95 budgets and drills DB-down recovery with a
//! flaky executor.
//!
//! Live SurrealDB 4.0 sidecar: `IBIS_SPIKE_SURREAL_URL` (default
//! `ws://127.0.0.1:38000`, root/root). Skips gracefully when unreachable
//! unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use ibis_ai::Client;
use ibis_core::config::Config;
use ibis_core::health::{HealthSection, MetricName};
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_db::{DbError, QueryOutcome};
use ibis_search::rows;
use ibis_server::assembly;
use ibis_server::health::{collector, probe};
use ibis_server::resources;
use ibis_server::sampling;
use ibis_server::state::AppState;
use tokio_util::sync::CancellationToken;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 768;
/// Upper bound for one harness query/probe. The collector itself is bounded by
/// `health.query_timeout_ms`; the harness must fail fast instead of hanging on
/// a half-open connection (the 24 h run cannot be trusted otherwise).
const QUERY_TIMEOUT: Duration = Duration::from_secs(15);

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    // The bounded gate can run two 5-minute phases over one DB
    // (`IBIS_SOAK_DB_NAME` + `IBIS_SOAK_REUSE`/`IBIS_SOAK_KEEP`); the real 24 h
    // run uses a fresh random database.
    let db_name = std::env::var("IBIS_SOAK_DB_NAME")
        .unwrap_or_else(|_| format!("t31_soak_{}", uuid::Uuid::new_v4().simple()));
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
    tokio::time::timeout(
        Duration::from_secs(60),
        schema::init_schema_with_dimension(exec.as_ref(), DIM),
    )
    .await
    .expect("schema init timed out")
    .expect("init schema");
    Some((exec, db_name))
}

async fn count(exec: &dyn Executor, table: &str) -> f64 {
    let outcome = tokio::time::timeout(
        QUERY_TIMEOUT,
        exec.execute(&format!("SELECT count() AS value FROM {table} GROUP ALL;")),
    )
    .await
    .expect("count timed out")
    .expect("count");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&values)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "value")))
        .unwrap_or(0.0)
}

async fn scalar(exec: &dyn Executor, sql: &str) -> f64 {
    let outcome = tokio::time::timeout(QUERY_TIMEOUT, exec.execute(sql))
        .await
        .expect("scalar timed out")
        .expect("scalar");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&values)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "value")))
        .unwrap_or(0.0)
}

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = tokio::time::timeout(
        QUERY_TIMEOUT,
        exec.execute(&format!("REMOVE DATABASE IF EXISTS {db_name};")),
    )
    .await;
}

async fn seed_pending(exec: &dyn Executor, count: usize) {
    for index in 0..count {
        let mut vars = Vars::new();
        vars.insert(
            "content".to_string(),
            ibis_db::value::Value::from_t(format!("soak pending review #{index}")),
        );
        tokio::time::timeout(
            QUERY_TIMEOUT,
            exec.smart_query(
                "CREATE memory SET kind = 'fact', content = $content, status = 'current', \
                 visibility = 'team', details = { review: 'pending' }, \
                 created_at = time::now() - 20d;",
                vars,
            ),
        )
        .await
        .expect("seed timed out")
        .expect("seed pending memory");
    }
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default)
        .max(1)
}

fn soak_config() -> Config {
    let mut cfg = Config::default();
    cfg.health.enabled = true;
    // Smoke defaults: 5 s light, 30 s full, 60 s rollup. The 24 h script
    // overrides to 60 s / 900 s / 3600 s (production cadence plus a frequent
    // enough rollup to exercise retention/outcomes).
    cfg.health.light_secs = env_u64("IBIS_SOAK_LIGHT_SECS", 5);
    cfg.health.full_secs = env_u64("IBIS_SOAK_FULL_SECS", 30);
    cfg.health.rollup_secs = env_u64("IBIS_SOAK_ROLLUP_SECS", 30);
    cfg.health.retention_days = 7;
    cfg.health.snapshot_retention_days = 1;
    cfg.health.query_timeout_ms = 2_000;
    cfg.health.advice.mode = "advise".to_string();
    cfg.health.notify.resource = false;
    cfg
}

fn p95(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let index = ((values.len() * 95) / 100).min(values.len() - 1);
    values[index]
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

/// Wraps the real executor and fails every statement while `down=true`.
struct FlakyExecutor {
    inner: Arc<dyn Executor>,
    down: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl Executor for FlakyExecutor {
    async fn execute(&self, sql: &str) -> Result<QueryOutcome, DbError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(DbError::Query {
                message: "soak: database down".to_string(),
                duration_ms: 0,
            });
        }
        self.inner.execute(sql).await
    }

    async fn smart_query(&self, sql: &str, vars: Vars) -> Result<QueryOutcome, DbError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(DbError::Query {
                message: "soak: database down".to_string(),
                duration_ms: 0,
            });
        }
        self.inner.smart_query(sql, vars).await
    }
}

#[tokio::test]
#[ignore = "long soak; run explicitly via scripts/wq14-t31-soak.ps1"]
async fn health_collector_soak_is_bounded_and_recovers_from_db_down() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    if std::env::var("IBIS_SOAK_REUSE").as_deref() != Ok("1") {
        seed_pending(exec.as_ref(), 60).await;
    }

    let mut cfg = soak_config();
    let temp_dir = match std::env::var("IBIS_SOAK_DB_PATH") {
        Ok(path) => {
            cfg.db_data_path = path;
            None
        }
        Err(_) => {
            let dir = tempfile::tempdir().expect("temp db path");
            cfg.db_data_path = dir.path().to_string_lossy().to_string();
            Some(dir)
        }
    };
    let _keep_temp_dir = temp_dir.as_ref();
    let seconds = std::env::var("IBIS_SOAK_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(60)
        .max(10);
    let state = test_state(exec.clone(), &cfg).await;

    // Collector loop: light every 2 s, full every 20 s, rollup every 60 s.
    let token = CancellationToken::new();
    let handle = collector::start(&state, token.clone()).expect("collector starts");
    let started = Instant::now();
    let mut first_db_bytes: Option<f64> = None;
    let mut last_db_bytes: Option<f64> = None;
    let mut first_journal_bytes: Option<f64> = None;
    let mut last_journal_bytes: Option<f64> = None;
    let mut max_advice: f64 = 0.0;
    let mut max_snapshots: f64 = 0.0;
    while started.elapsed() < Duration::from_secs(seconds) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let snapshots = count(exec.as_ref(), "health_snapshot").await;
        let samples = count(exec.as_ref(), "metric_sample").await;
        let advice = count(exec.as_ref(), "health_advice").await;
        max_snapshots = max_snapshots.max(snapshots);
        max_advice = max_advice.max(advice);
        assert!(
            samples <= snapshots.max(1.0) * 90.0,
            "metric_sample growth is not bounded: samples={samples} snapshots={snapshots}"
        );
        assert!(
            advice <= 20.0,
            "advice storm: {advice} rows (max_per_day=20)"
        );
        if let Some(snapshot) = tokio::time::timeout(
            QUERY_TIMEOUT,
            ibis_search::health::latest_snapshot(exec.as_ref(), None),
        )
        .await
        .expect("latest snapshot timed out")
        .expect("latest snapshot")
        {
            let storage = snapshot.section(HealthSection::Storage);
            let db_bytes = storage
                .iter()
                .find(|sample| sample.name == MetricName::StorageDbBytes)
                .map(|sample| sample.value);
            let journal_bytes = storage
                .iter()
                .find(|sample| sample.name == MetricName::StorageDbJournalBytes)
                .map(|sample| sample.value)
                .unwrap_or(0.0);
            if let Some(value) = db_bytes {
                first_db_bytes.get_or_insert(value);
                last_db_bytes = Some(value);
                first_journal_bytes.get_or_insert(journal_bytes);
                last_journal_bytes = Some(journal_bytes);
            }
        }
    }
    token.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;

    let snapshots = count(exec.as_ref(), "health_snapshot").await;
    let samples = count(exec.as_ref(), "metric_sample").await;
    let advice = count(exec.as_ref(), "health_advice").await;
    let rollup_stamped = scalar(
        exec.as_ref(),
        "SELECT count() AS value FROM system:health WHERE last_rollup_at != NONE GROUP ALL;",
    )
    .await;
    assert!(snapshots >= 2.0, "collector wrote snapshots: {snapshots}");
    assert!(advice >= 1.0, "review_backlog advice exists: {advice}");
    assert!(advice <= 20.0, "no advice storm: {advice}");
    // `health_advice_dedupe` is a UNIQUE index, so the count is also the
    // number of distinct keys; the T1.5/T2.3 live suites assert the upsert.
    if seconds >= cfg.health.rollup_secs {
        assert!(
            rollup_stamped >= 1.0,
            "the rollup cadence ran at least once"
        );
    }
    let growth = match (first_db_bytes, last_db_bytes) {
        (Some(first), Some(last)) if first > 0.0 => (last - first) / first,
        _ => 0.0,
    };
    let absolute_growth = match (first_db_bytes, last_db_bytes) {
        (Some(first), Some(last)) => (last - first).max(0.0),
        _ => 0.0,
    };
    let absolute_growth_mib = absolute_growth / (1024.0 * 1024.0);
    let journal_mib = last_journal_bytes.unwrap_or(0.0) / (1024.0 * 1024.0);
    let journal_growth = match (first_journal_bytes, last_journal_bytes) {
        (Some(first), Some(last)) if first > 0.0 => (last - first) / first,
        _ => 0.0,
    };
    // `storage.db.bytes` is the whole data directory, including the SurrealKV
    // write-ahead journal. The journal grows with every write and is not
    // durable product data; a 24 h run with a 1 MB baseline would otherwise
    // fail on the journal alone. Keep the relative gate for a meaningful
    // baseline (the bounded smoke) and add a small absolute bound for the long
    // run; the journal itself has a separate cap.
    assert!(
        growth < 1.0 || absolute_growth < 100.0 * 1024.0 * 1024.0,
        "DB byte growth over the soak is bounded: growth={growth:.4} absolute={absolute_growth_mib:.2} MiB"
    );
    assert!(
        journal_mib < 512.0,
        "DB journal growth is bounded: journal={journal_mib:.2} MiB"
    );

    // p95 budgets on a quiet store (the collector is stopped).
    let target = probe::ProbeTarget {
        url: std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string()),
        ns: NS.to_string(),
        db: db_name.clone(),
        user: "root".to_string(),
        pass: "root".to_string(),
        timeout_ms: 2_000,
    };
    let mut light = Vec::new();
    for _ in 0..100 {
        let start = Instant::now();
        let snapshot = tokio::time::timeout(
            QUERY_TIMEOUT,
            probe::collect_light(&cfg, &target, Some(exec.as_ref())),
        )
        .await
        .expect("light probe timed out");
        light.push(start.elapsed().as_secs_f64() * 1_000.0);
        assert_ne!(snapshot.status, ibis_core::health::HealthStatus::Error);
    }
    let mut full = Vec::new();
    for _ in 0..10 {
        let start = Instant::now();
        let _ = tokio::time::timeout(
            QUERY_TIMEOUT,
            probe::collect_snapshot(&cfg, &target, None, Some(exec.as_ref())),
        )
        .await
        .expect("full probe timed out");
        full.push(start.elapsed().as_secs_f64() * 1_000.0);
    }
    let light_p95 = p95(&mut light);
    let full_p95 = p95(&mut full);
    assert!(light_p95 < 50.0, "light p95 {light_p95} ms >= 50 ms");
    assert!(full_p95 < 2_000.0, "full p95 {full_p95} ms >= 2 s");

    // DB-down recovery: a flaky executor fails every statement for a bounded
    // window; the collector must keep running and resume writes on recovery.
    let mut flaky_cfg = soak_config();
    flaky_cfg.health.light_secs = 1;
    flaky_cfg.health.full_secs = 3_600;
    flaky_cfg.health.rollup_secs = 3_600;
    flaky_cfg.health.advice.mode = "off".to_string();
    let down = Arc::new(AtomicBool::new(false));
    let flaky = Arc::new(FlakyExecutor {
        inner: exec.clone(),
        down: down.clone(),
    }) as Arc<dyn Executor>;
    let flaky_state = test_state(flaky, &flaky_cfg).await;
    let flaky_token = CancellationToken::new();
    let flaky_handle =
        collector::start(&flaky_state, flaky_token.clone()).expect("flaky collector starts");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let before_down = count(exec.as_ref(), "health_snapshot").await;
    down.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let during_down = count(exec.as_ref(), "health_snapshot").await;
    assert_eq!(
        before_down, during_down,
        "DB down: no snapshot write while every statement fails"
    );
    down.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(4)).await;
    let after_recovery = count(exec.as_ref(), "health_snapshot").await;
    assert!(
        after_recovery > during_down,
        "DB recovery: writes resume (down={during_down} after={after_recovery})"
    );
    flaky_token.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), flaky_handle).await;

    eprintln!(
        "SOAK seconds={seconds} snapshots={snapshots} samples={samples} advice={advice} \
         max_advice={max_advice} max_snapshots={max_snapshots} growth={growth:.4} \
         growth_mib={absolute_growth_mib:.2} journal_mib={journal_mib:.2} \
         journal_growth={journal_growth:.4} \
         light_p95_ms={light_p95:.2} full_p95_ms={full_p95:.2} \
         db_down_stable={before_down}->{during_down} recovery={after_recovery}"
    );

    if std::env::var("IBIS_SOAK_KEEP").as_deref() != Ok("1") {
        drop_scratch(exec.as_ref(), &db_name).await;
    }
}
