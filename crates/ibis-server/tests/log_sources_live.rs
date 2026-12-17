//! WQ-11 T2.4 — review/monitor over the three T0.1 fixture families.
//!
//! Seeds `log_source` through the real analyzer (legacy, monorepo/api,
//! rolling v1/v2), then exercises list/detail/confirm/mute/re-infer on a
//! scratch database. Skipped unless a live SurrealDB is reachable; set
//! `IBIS_LIVE_REQUIRED=1` to make it a hard gate.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`).

use std::path::PathBuf;
use std::sync::Arc;

use ibis_core::config::Config;
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_ingest_logs::LogAnalyzer;
use ibis_server::log_sources::{self, BulkConfirmRequest, ConfirmRequest, ListQuery, MuteRequest};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_wq11_t24";

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("wq11t24_{}", uuid::Uuid::new_v4().simple());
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
    let exec: Arc<dyn Executor> = Arc::new(exec);
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    Some((exec, db_name))
}

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn config() -> Arc<Config> {
    let mut cfg = Config::default();
    cfg.log_ingestion.version_aware.enabled = true;
    Arc::new(cfg)
}

fn fixture(path: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../evaluations/logs")
        .join(path)
        .to_string_lossy()
        .into_owned()
}

async fn seed(exec: &Arc<dyn Executor>, path: &str, project: &str, explicit: &str) {
    let _ = LogAnalyzer::new_with_project_version(
        &fixture(path),
        project,
        explicit,
        Some(config()),
        Some(exec.clone()),
        None,
    )
    .await;
}

#[tokio::test]
async fn review_flow_on_the_three_fixture_families() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    seed(&exec, "legacy/app.log", "legacy", "").await;
    seed(&exec, "monorepo/api/orders.log", "acme", "").await;
    seed(&exec, "monorepo/api/billing.log", "acme", "").await;
    seed(&exec, "rolling/orders@v1.log", "acme", "").await;
    seed(&exec, "rolling/orders@v2.log", "acme", "").await;

    let list = log_sources::list_sources(Some(exec.as_ref()), &ListQuery::default())
        .await
        .expect("list");
    assert_eq!(list.sources.len(), 5, "{list:?}");
    let legacy = list
        .sources
        .iter()
        .find(|source| source.project == "legacy")
        .expect("legacy row");
    assert_eq!(legacy.state, "review", "legacy needs review");
    let v14 = list
        .sources
        .iter()
        .find(|source| source.version_ref.as_deref() == Some("1.4.2"))
        .expect("rolling 1.4.2");
    assert_eq!(v14.state, "auto", "high-confidence rolling 1.4.2");
    let v15 = list
        .sources
        .iter()
        .find(|source| source.version_ref.as_deref() == Some("1.5.0"))
        .expect("rolling 1.5.0");
    assert_eq!(v15.state, "auto", "high-confidence rolling 1.5.0");

    // H2: high-confidence current rows should dominate the rows that actually
    // need a human decision (stale versions do not).
    let auto = list.counts.get("auto").copied().unwrap_or(0);
    let review = list.counts.get("review").copied().unwrap_or(0);
    let manual = list.counts.get("manual").copied().unwrap_or(0);
    let denom = auto + review + manual;
    assert!(denom > 0);
    assert!(
        auto as f64 / denom as f64 >= 0.70,
        "auto={auto} review={review} manual={manual}\n{list:#?}"
    );

    // Detail exposes the evidence and files without log content.
    let legacy = list
        .sources
        .iter()
        .find(|source| source.pattern == "app")
        .expect("legacy row");
    let detail = log_sources::detail_source(Some(exec.as_ref()), &legacy.id)
        .await
        .expect("detail");
    assert_eq!(detail.source.id, legacy.id);
    assert!(!detail.files.is_empty());
    assert!(detail.reinfer_available);

    // WQ-11 T2.4 monitor: a `has_entry` edge is counted per source and file.
    let file_id = detail.files[0].id.clone();
    exec.execute(&format!(
        "UPSERT log_entry:t24_probe SET created_at = time::now(); \
         RELATE {file_id}->has_entry->log_entry:t24_probe;"
    ))
    .await
    .expect("seed anomaly edge");
    let monitored = log_sources::list_sources(Some(exec.as_ref()), &ListQuery::default())
        .await
        .expect("list with anomaly");
    let legacy_monitored = monitored
        .sources
        .iter()
        .find(|source| source.id == legacy.id)
        .expect("legacy monitored");
    assert_eq!(legacy_monitored.anomalies, 1, "{legacy_monitored:?}");
    let detail_monitored = log_sources::detail_source(Some(exec.as_ref()), &legacy.id)
        .await
        .expect("detail with anomaly");
    assert_eq!(detail_monitored.files[0].anomalies, 1);

    // Confirm -> manual, audit fields, and apply-to-pattern.
    let confirmed = log_sources::confirm_source(
        Some(exec.as_ref()),
        &legacy.id,
        &ConfirmRequest {
            actor: Some("owner".into()),
            note: Some("legacy baseline accepted".into()),
            apply_to_pattern: true,
            resolved_commit: None,
            branch: None,
            env: None,
            host: None,
        },
    )
    .await
    .expect("confirm");
    let legacy_after = confirmed
        .sources
        .iter()
        .find(|source| source.id == legacy.id)
        .expect("legacy after confirm");
    assert_eq!(legacy_after.state, "manual");
    assert_eq!(legacy_after.confirmed_by.as_deref(), Some("owner"));

    // Mute/unmute.
    let muted = log_sources::mute_source(
        Some(exec.as_ref()),
        &legacy.id,
        &MuteRequest {
            muted: true,
            actor: Some("owner".into()),
        },
    )
    .await
    .expect("mute");
    assert!(
        muted
            .sources
            .iter()
            .find(|source| source.id == legacy.id)
            .expect("muted row")
            .muted
    );
    let unmuted = log_sources::mute_source(
        Some(exec.as_ref()),
        &legacy.id,
        &MuteRequest {
            muted: false,
            actor: Some("owner".into()),
        },
    )
    .await
    .expect("unmute");
    assert!(
        !unmuted
            .sources
            .iter()
            .find(|source| source.id == legacy.id)
            .expect("unmuted row")
            .muted
    );

    // Bulk confirm of the high-confidence rows.
    let bulk = log_sources::bulk_confirm(
        Some(exec.as_ref()),
        &BulkConfirmRequest {
            state: Some("auto".into()),
            project: None,
            ids: None,
            actor: Some("owner".into()),
            note: None,
        },
    )
    .await
    .expect("bulk confirm");
    assert!(bulk.counts.get("manual").copied().unwrap_or(0) >= 2);

    // Re-infer is a read-only proposal from the existing file header.
    let rolling = list
        .sources
        .iter()
        .find(|source| source.version_ref.as_deref() == Some("1.5.0"))
        .expect("rolling v2");
    let proposal = log_sources::reinfer_source(&config(), Some(exec.as_ref()), &rolling.id)
        .await
        .expect("reinfer");
    assert_eq!(proposal.current.id, rolling.id);
    assert!(!proposal.proposed.version_source.is_empty());

    drop_scratch(exec.as_ref(), &db_name).await;
}
