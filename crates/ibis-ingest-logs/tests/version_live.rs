//! WQ-11 T2.2 — deterministic `version_ref` acquisition on a live store.
//!
//! Proves the provenance round-trip: the header banner fills `log_source`
//! (`version_ref`, `version_source`, `confidence`, `resolved_commit`, `branch`,
//! `env`, `host`, `warnings`) and the version is part of the `log_file` id; an
//! explicit version wins; a legacy file falls back to the project baseline; and
//! `version_aware.enabled=false` keeps the pre-T2.2 identity.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). One scratch database per test, removed at the end.

use std::sync::Arc;

use ibis_core::config::Config;
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_ingest_logs::LogAnalyzer;
use surrealdb::types::{Object, Value};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_wq11";

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("wq11t22_{}", uuid::Uuid::new_v4().simple());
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

fn config(version_aware: bool) -> Arc<Config> {
    let mut cfg = Config::default();
    cfg.log_ingestion.version_aware.enabled = version_aware;
    Arc::new(cfg)
}

fn string_field(row: &Object, key: &str) -> Option<String> {
    match row.get(key) {
        Some(Value::String(value)) => Some(value.clone()),
        _ => None,
    }
}

fn float_field(row: &Object, key: &str) -> Option<f64> {
    match row.get(key) {
        Some(Value::Number(value)) => value.to_f64(),
        _ => None,
    }
}

async fn log_source_row(exec: &dyn Executor, id: &str) -> Object {
    let outcome = exec
        .smart_query(&format!("SELECT * FROM {id};"), Vars::new())
        .await
        .expect("log_source select");
    let Some(Value::Array(rows)) = outcome.first() else {
        panic!("expected an array result");
    };
    let Some(Value::Object(row)) = rows.first() else {
        panic!("expected a log_source row");
    };
    row.clone()
}

#[tokio::test]
async fn h2_fixture_auto_confirmation_rate() {
    let fixtures = [
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../evaluations/logs/legacy/app.log"
            ),
            false,
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../evaluations/logs/monorepo/api/orders.log"
            ),
            true,
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../evaluations/logs/monorepo/api/billing.log"
            ),
            true,
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../evaluations/logs/rolling/orders@v1.log"
            ),
            true,
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../evaluations/logs/rolling/orders@v2.log"
            ),
            true,
        ),
    ];
    let mut confirmed = 0usize;
    for (path, expected_high) in fixtures {
        let lines =
            ibis_ingest_logs::version::read_header_lines(path, ibis_ingest_logs::HEADER_SCAN_LINES)
                .await;
        let result = ibis_ingest_logs::acquire_version(&ibis_ingest_logs::VersionInput {
            header_lines: &lines,
            path,
            ..Default::default()
        });
        assert_eq!(
            result.is_high_confidence(),
            expected_high,
            "{path}: {result:?}"
        );
        confirmed += usize::from(result.is_high_confidence());
    }
    let rate = confirmed as f64 / fixtures.len() as f64;
    eprintln!(
        "[WQ11-T2.2] auto-confirmed {confirmed}/{} ({:.0}%)",
        fixtures.len(),
        rate * 100.0
    );
    assert!(
        rate >= 0.70,
        "H2 requires >=70% auto-confirmed sources, got {rate:.2}"
    );
}

#[tokio::test]
async fn header_provenance_round_trips_and_explicit_wins() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let header_path = dir.path().join("orders.log");
    std::fs::write(
        &header_path,
        "2026-11-16T09:00:00.000Z INFO orders-api Starting orders-api version=1.4.2 \
         commit=4c1d9ab branch=release/1.4 env=prod\n\
         2026-11-16T09:00:01.000Z INFO orders-api GET /v1/orders 200\n",
    )
    .expect("write header fixture");
    let header_path = header_path.to_string_lossy().into_owned();

    let analyzer = LogAnalyzer::new_with_project_version(
        &header_path,
        "orders",
        "",
        Some(config(true)),
        Some(exec.clone()),
        None,
    )
    .await;
    let version = analyzer.version.as_ref().expect("version acquired");
    assert_eq!(version.version_ref.as_deref(), Some("1.4.2"));
    assert_eq!(version.version_source, "log_header");
    assert_eq!(version.resolved_commit.as_deref(), Some("4c1d9ab"));
    assert_eq!(version.branch.as_deref(), Some("release/1.4"));
    assert_eq!(version.env.as_deref(), Some("prod"));
    assert!(version.confidence >= 0.8);
    assert!(
        analyzer.log_file_id.contains("1_4_2"),
        "the version is part of the log_file identity: {}",
        analyzer.log_file_id
    );

    let row = log_source_row(exec.as_ref(), &analyzer.log_source_id).await;
    assert_eq!(string_field(&row, "version_ref").as_deref(), Some("1.4.2"));
    assert_eq!(
        string_field(&row, "version_source").as_deref(),
        Some("log_header")
    );
    assert_eq!(
        string_field(&row, "resolved_commit").as_deref(),
        Some("4c1d9ab")
    );
    assert_eq!(string_field(&row, "branch").as_deref(), Some("release/1.4"));
    assert_eq!(string_field(&row, "env").as_deref(), Some("prod"));
    assert!(string_field(&row, "host").is_some());
    assert!(float_field(&row, "confidence").is_some_and(|value| value >= 0.8));

    // Explicit layer 1: exact, and a different source version.
    let explicit = LogAnalyzer::new_with_project_version(
        &header_path,
        "orders",
        "9.9.9",
        Some(config(true)),
        Some(exec.clone()),
        None,
    )
    .await;
    let version = explicit.version.as_ref().expect("explicit version");
    assert_eq!(version.version_ref.as_deref(), Some("9.9.9"));
    assert_eq!(version.version_source, "explicit");
    assert_eq!(version.confidence, 1.0);
    assert_ne!(explicit.log_source_id, analyzer.log_source_id);
    let row = log_source_row(exec.as_ref(), &explicit.log_source_id).await;
    assert_eq!(string_field(&row, "version_ref").as_deref(), Some("9.9.9"));
    assert_eq!(
        string_field(&row, "version_source").as_deref(),
        Some("explicit")
    );

    // Legacy: no metadata -> provisional baseline, no version segment.
    let legacy_path = dir.path().join("app.log");
    std::fs::write(
        &legacy_path,
        "2026-11-14T08:00:01.112Z INFO legacy-orders Application starting \
         (legacy build, version metadata not emitted)\n",
    )
    .expect("write legacy fixture");
    let legacy = LogAnalyzer::new_with_project_version(
        legacy_path.to_string_lossy().as_ref(),
        "legacy",
        "",
        Some(config(true)),
        Some(exec.clone()),
        None,
    )
    .await;
    let version = legacy.version.as_ref().expect("baseline result");
    assert_eq!(version.version_ref, None);
    assert_eq!(version.version_source, "project_baseline");
    assert_eq!(version.confidence, 0.0);
    assert!(
        !legacy.log_file_id.contains("__-__"),
        "an unknown version keeps the T1.3-compatible id: {}",
        legacy.log_file_id
    );

    // Flag off: no acquisition, the pre-T2.2 identity is untouched.
    let off = LogAnalyzer::new_with_project_version(
        &header_path,
        "orders-off",
        "",
        Some(config(false)),
        Some(exec.clone()),
        None,
    )
    .await;
    assert!(off.version.is_none());
    assert_eq!(
        off.log_source_id,
        ibis_ingest_logs::resolve_log_identity(&header_path, "orders-off")
            .source
            .record_id()
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}
