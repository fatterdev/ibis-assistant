//! WQ-14 T1.2 - shadow access log without the enforce-only fold.
//!
//! Live SurrealDB 4.0 sidecar: `IBIS_SPIKE_SURREAL_URL` (default
//! `ws://127.0.0.1:38000`, root/root). Skips gracefully when unreachable
//! unless `IBIS_LIVE_REQUIRED=1`.
//!
//! Asserts the D5 contract: `mode=shadow` writes `memory_access` rows, but
//! `access_count`/`last_accessed_at` and `co_activated` stay untouched.

use std::sync::Arc;

use ibis_core::config::MemoryDynamicsConfig;
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::dynamics::DynamicsSettings;
use ibis_search::rows;
use ibis_search::{ActorContext, SearchService};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 768;

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t12_shadow_{}", uuid::Uuid::new_v4().simple());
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
    let outcome = exec.execute(sql).await.expect("scalar query");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&values)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "value")))
        .unwrap_or(0.0)
}

async fn text(exec: &dyn Executor, sql: &str) -> String {
    let outcome = exec.execute(sql).await.expect("text query");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&values)
        .first()
        .map(|row| rows::scalar_string(rows::field(row, "value")))
        .unwrap_or_default()
}

async fn count(exec: &dyn Executor, table: &str) -> f64 {
    scalar(
        exec,
        &format!("SELECT count() AS value FROM {table} GROUP ALL;"),
    )
    .await
}

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

#[tokio::test]
async fn shadow_writes_memory_access_without_folding_access_count() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };

    let mut service = SearchService::new(Some(exec.clone()), None);
    service.dynamics = DynamicsSettings::from_config(&MemoryDynamicsConfig {
        enabled: true,
        mode: "shadow".to_string(),
        ..Default::default()
    });

    let mut params = AddMemoryParams {
        project_name: ibis_db::ids::new_repo_id(),
        kind: "fact".to_string(),
        title: "shadow access".to_string(),
        content: "shadow access body".to_string(),
        visibility: "team".to_string(),
        embedding: vec![0.1; DIM],
        ..Default::default()
    };
    let id = service
        .add_memory(&ActorContext::LOCAL, &mut params)
        .await
        .expect("add memory");

    let before = scalar(&*exec, &format!("SELECT access_count AS value FROM {id};")).await;
    let last_before = text(
        &*exec,
        &format!("SELECT last_accessed_at AS value FROM {id};"),
    )
    .await;

    service
        .record_hit_activity(
            &ActorContext::LOCAL,
            "where is the shadow access",
            "",
            "s1",
            &[(id.clone(), 0.9)],
            "vector",
        )
        .await;
    assert_eq!(service.buffer.len().await, 1, "one buffered access");

    let report = service.buffer.flush(&*exec, DIM).await.expect("flush");
    assert_eq!(report.accesses, 1, "{report:?}");
    assert_eq!(report.synapses, 0, "co-activation is enforce-only");
    assert_eq!(count(&*exec, "memory_access").await, 1.0);

    let after = scalar(&*exec, &format!("SELECT access_count AS value FROM {id};")).await;
    assert_eq!(after, before, "shadow must not fold access_count");
    let last_after = text(
        &*exec,
        &format!("SELECT last_accessed_at AS value FROM {id};"),
    )
    .await;
    assert_eq!(
        last_after, last_before,
        "shadow must not fold last_accessed_at"
    );
    assert_eq!(
        count(&*exec, "co_activated").await,
        0.0,
        "shadow must not write co_activated"
    );

    drop_scratch(&*exec, &db_name).await;
}
