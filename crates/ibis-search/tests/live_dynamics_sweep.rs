//! Live decay sweep (`T3.5`): materialization, stale marking, access
//! aggregation, edge decay and the 10k-row latency gate against SurrealDB
//! 4.0.0.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). The test creates its own scratch database and skips gracefully
//! when the server is unreachable unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::Arc;
use std::time::Instant;

use ibis_core::config::MemoryDynamicsConfig;
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_search::memory::dynamics::{DynamicsSettings, DEFAULT_SWEEP_BATCH};
use ibis_search::SearchService;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t35_{}", uuid::Uuid::new_v4().simple());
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
    schema::init_schema_with_dimension(exec.as_ref(), 8)
        .await
        .expect("init schema at the configured dimension");
    Some((exec, db_name))
}

fn service(exec: Arc<dyn Executor>) -> SearchService {
    let mut service = SearchService::new(Some(exec), None);
    service.dynamics = DynamicsSettings::from_config(&MemoryDynamicsConfig {
        enabled: true,
        mode: "enforce".to_string(),
        decay_sweep: ibis_core::config::MemoryDynamicsSubsystemConfig { enabled: true },
        ..Default::default()
    });
    service
}

async fn seed(exec: &dyn Executor) {
    let sql = r#"
        CREATE memory:sweep_old SET kind = 'fact', content = 'old medium', status = 'current',
            memory_tier = 'medium', relevance_weight = 1.0, decay_rate = 0.02,
            access_count = 0, pinned = false, structural_state = 'valid',
            created_at = time::now() - 200d;
        CREATE memory:sweep_pinned SET kind = 'rule', content = 'pinned rule', status = 'current',
            memory_tier = 'fast', relevance_weight = 1.0, decay_rate = 0.10,
            access_count = 0, pinned = true, structural_state = 'deleted',
            created_at = time::now() - 200d;
        CREATE memory:sweep_slow SET kind = 'constraint', content = 'slow constraint', status = 'current',
            memory_tier = 'slow', relevance_weight = 1.0, decay_rate = 0.002,
            access_count = 0, pinned = false, structural_state = 'valid',
            created_at = time::now() - 1000d;
        CREATE memory:sweep_fresh SET kind = 'fact', content = 'fresh', status = 'current',
            memory_tier = 'medium', relevance_weight = 1.0, decay_rate = 0.02,
            access_count = 0, pinned = false, structural_state = 'valid',
            created_at = time::now();
        CREATE memory:sweep_acc SET kind = 'fact', content = 'accessed', status = 'current',
            memory_tier = 'medium', relevance_weight = 1.0, decay_rate = 0.02,
            access_count = 0, pinned = false, structural_state = 'valid',
            residual_surprise = 1.0, created_at = time::now() - 30d;
        CREATE memory:sweep_edge_a SET kind = 'fact', content = 'edge a', status = 'current',
            memory_tier = 'medium', relevance_weight = 1.0, decay_rate = 0.02,
            access_count = 0, pinned = false, structural_state = 'valid',
            created_at = time::now();
        CREATE memory:sweep_edge_b SET kind = 'fact', content = 'edge b', status = 'current',
            memory_tier = 'medium', relevance_weight = 1.0, decay_rate = 0.02,
            access_count = 0, pinned = false, structural_state = 'valid',
            created_at = time::now();
        RELATE memory:sweep_edge_a->co_activated->memory:sweep_edge_b
            SET synaptic_weight = 1.0, glial_trace = 0.0, coactivation_count = 1,
                last_coactivated_at = time::now() - 30d;
        RELATE memory:sweep_edge_a->derived_from->memory:sweep_edge_b
            SET synaptic_weight = 1.0, glial_trace = 0.0, coactivation_count = 1,
                last_coactivated_at = time::now() - 30d,
                last_decay_at = time::now() - 30d;
        CREATE memory_access SET memory = memory:sweep_acc, channel = 'vector',
            accessed_at = time::now() - 2d;
        CREATE memory_access SET memory = memory:sweep_acc, channel = 'lexical',
            accessed_at = time::now() - 1d;
        CREATE memory_access SET memory = memory:sweep_acc, channel = 'context',
            accessed_at = time::now() - 3d;
    "#;
    exec.smart_query(sql, Vars::new())
        .await
        .expect("seed sweep estate");
}

async fn scalar(exec: &dyn Executor, sql: &str) -> Option<String> {
    let outcome = exec.execute(sql).await.expect("query");
    let rows = ibis_search::rows::normalize_rows(&outcome).unwrap_or_default();
    let row = ibis_search::rows::object_rows(&rows).into_iter().next()?;
    let value = ibis_search::rows::field(row, "v");
    Some(ibis_search::rows::scalar_string(value))
}

#[tokio::test]
async fn decay_sweep_materializes_marks_stale_and_decays_edges() {
    let Some((exec, _db)) = connect_scratch().await else {
        return;
    };
    seed(exec.as_ref()).await;
    let service = service(exec.clone());

    let report = service
        .decay_sweep(DEFAULT_SWEEP_BATCH)
        .await
        .expect("first sweep");
    assert_eq!(report.memories_scanned, 7);
    assert!(report.stale_marked >= 1, "the 200-day medium row is stale");
    assert!(report.edges_updated >= 1);
    assert_eq!(report.batches, 3, "memory batch + two edge batches");

    // Old medium: materialized to the 0.20 floor and stale.
    assert_eq!(
        scalar(exec.as_ref(), "SELECT status AS v FROM memory:sweep_old;")
            .await
            .as_deref(),
        Some("stale")
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT relevance_weight AS v FROM memory:sweep_old;"
        )
        .await
        .as_deref(),
        Some("0.2")
    );

    // Pinned wins over deletion and age; slow is floored but never stale.
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT status AS v FROM memory:sweep_pinned;"
        )
        .await
        .as_deref(),
        Some("current")
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT relevance_weight AS v FROM memory:sweep_pinned;"
        )
        .await
        .as_deref(),
        Some("1")
    );
    assert_eq!(
        scalar(exec.as_ref(), "SELECT status AS v FROM memory:sweep_slow;")
            .await
            .as_deref(),
        Some("current")
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT relevance_weight AS v FROM memory:sweep_slow;"
        )
        .await
        .as_deref(),
        Some("0.6")
    );
    // Fresh row stays current.
    assert_eq!(
        scalar(exec.as_ref(), "SELECT status AS v FROM memory:sweep_fresh;")
            .await
            .as_deref(),
        Some("current")
    );

    // The access log is folded into the row.
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT access_count AS v FROM memory:sweep_acc;"
        )
        .await
        .as_deref(),
        Some("3")
    );
    // The access fold also decays residual surprise by `residual_gamma`
    // (0.8) once per sweep, making promotion reachable through real usage.
    let residual = scalar(
        exec.as_ref(),
        "SELECT residual_surprise AS v FROM memory:sweep_acc;",
    )
    .await
    .expect("residual")
    .parse::<f64>()
    .expect("residual number");
    assert!((residual - 0.8).abs() < 1e-9, "residual {residual}");
    // The bulk SQL mirrors `sweep_step`: 1 access day, 3 accesses ->
    // λ = 0.02 / (1 + 0.15·ln(4)) ≈ 0.01656, weight ≈ 0.9836.
    let accessed_weight = scalar(
        exec.as_ref(),
        "SELECT relevance_weight AS v FROM memory:sweep_acc;",
    )
    .await
    .expect("accessed weight")
    .parse::<f64>()
    .expect("weight number");
    assert!(
        (accessed_weight - 0.9836).abs() < 0.01,
        "accessed weight {accessed_weight}"
    );

    // The edge decayed from a=0 over 30 days (0.02/day -> ~0.549).
    let weight = scalar(
        exec.as_ref(),
        "SELECT synaptic_weight AS v FROM co_activated;",
    )
    .await
    .expect("edge weight")
    .parse::<f64>()
    .expect("weight number");
    assert!(
        (weight - (-0.02f64 * 30.0).exp()).abs() < 0.01,
        "edge weight {weight}"
    );
    let derived_weight = scalar(
        exec.as_ref(),
        "SELECT synaptic_weight AS v FROM derived_from;",
    )
    .await
    .expect("derived weight")
    .parse::<f64>()
    .expect("weight number");
    assert!(
        (derived_weight - (-0.02f64 * 30.0).exp()).abs() < 0.01,
        "derived_from weight {derived_weight}"
    );

    // Idempotent at the same clock: a second sweep does not move the weights
    // or mark more rows stale.
    let before = scalar(
        exec.as_ref(),
        "SELECT relevance_weight AS v FROM memory:sweep_fresh;",
    )
    .await;
    let second = service
        .decay_sweep(DEFAULT_SWEEP_BATCH)
        .await
        .expect("second sweep");
    assert_eq!(second.stale_marked, 0);
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT relevance_weight AS v FROM memory:sweep_fresh;"
        )
        .await,
        before
    );
    let edge_after = scalar(
        exec.as_ref(),
        "SELECT synaptic_weight AS v FROM co_activated;",
    )
    .await
    .expect("edge weight")
    .parse::<f64>()
    .expect("weight number");
    assert!(
        (edge_after - weight).abs() < 1e-6,
        "edge decayed twice: {weight} -> {edge_after}"
    );
}

#[tokio::test]
#[ignore = "hardware-sensitive 10k latency gate; run explicitly on the reference machine"]
async fn decay_sweep_handles_10k_rows_under_two_seconds() {
    let Some((exec, _db)) = connect_scratch().await else {
        return;
    };
    let mut sql = String::from("BEGIN TRANSACTION;\n");
    for index in 0..10_000 {
        sql.push_str(&format!(
            "CREATE memory:bulk_{index:05} SET kind = 'fact', content = 'bulk {index}', \
             status = 'current', memory_tier = 'medium', relevance_weight = 1.0, \
             decay_rate = 0.02, access_count = 0, pinned = false, \
             structural_state = 'valid', created_at = time::now() - 30d;\n"
        ));
    }
    sql.push_str("COMMIT TRANSACTION;");
    exec.smart_query(&sql, Vars::new())
        .await
        .expect("seed 10k rows");

    let service = service(exec.clone());
    let started = Instant::now();
    let report = service
        .decay_sweep(DEFAULT_SWEEP_BATCH)
        .await
        .expect("10k sweep");
    let elapsed = started.elapsed();
    assert_eq!(report.memories_scanned, 10_000);
    assert!(
        elapsed.as_secs_f64() < 2.0,
        "10k-row sweep took {:?} (gate < 2s)",
        elapsed
    );
    eprintln!(
        "10k sweep: {:?}, batches={}, updated={}",
        elapsed, report.batches, report.memories_updated
    );
}
