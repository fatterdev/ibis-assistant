//! WQ-11 T2.1 — `log_source` schema and the non-destructive `log_file`
//! identity (live evidence).
//!
//! One shared SurrealDB 4.0.0 (`IBIS_SPIKE_SURREAL_URL`, default
//! `ws://127.0.0.1:38000`, root/root), one scratch database per test removed
//! at the end. With `IBIS_LIVE_REQUIRED=1` an unreachable server FAILS instead
//! of skipping.
//!
//! Pinned behavior:
//! - two projects with `app.log` get distinct `log_source`/`log_file` rows and
//!   independent offsets;
//! - the `project -> has_log -> log_file` edge is idempotent;
//! - a legacy basename row is read (never rewritten) and its offset is adopted
//!   only when it still points at the same path;
//! - `_ingest` ids are byte-for-byte the T1.3 ones.

use std::sync::Arc;

use ibis_db::executor::{vars, Executor, SurrealDbExecutor, Vars};
use ibis_db::ids::{format_record_id, sanitize_id};
use ibis_db::schema;
use ibis_db::value::{RecordId, SurrealValue, I64};

use ibis_ingest_logs::LogAnalyzer;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";

async fn connect_scratch(prefix: &str) -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
    let exec = match SurrealDbExecutor::connect(&url, NS, &db_name, "root", "root").await {
        Ok(exec) => exec,
        Err(err) => {
            if std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1") {
                panic!("IBIS_LIVE_REQUIRED=1 but SurrealDB is unreachable: {err}");
            }
            eprintln!("[WQ11-T21] live: SurrealDB not reachable ({err}), skipping");
            return None;
        }
    };
    let exec = Arc::new(exec) as Arc<dyn Executor>;
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    Some((exec, db_name))
}

async fn cleanup(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

#[derive(Debug, SurrealValue)]
struct LogFileRow {
    path: Option<String>,
    file_name: Option<String>,
    log_source: Option<RecordId>,
    offset: Option<I64>,
    tokens_used: Option<I64>,
}

#[derive(Debug, SurrealValue)]
struct LogSourceRow {
    project_key: Option<String>,
    source_id: Option<String>,
    version_ref: Option<String>,
}

#[derive(Debug, SurrealValue)]
struct CountRow {
    n: Option<I64>,
}

async fn read_log_file(exec: &dyn Executor, id: &str) -> Option<LogFileRow> {
    let sql = format!("SELECT path, file_name, log_source, offset, tokens_used FROM {id};");
    let rows: Vec<LogFileRow> = exec
        .smart_query(&sql, Vars::new())
        .await
        .ok()?
        .rows(&sql)
        .ok()?;
    rows.into_iter().next()
}

async fn read_log_source(exec: &dyn Executor, id: &str) -> Option<LogSourceRow> {
    let sql = format!("SELECT project_key, source_id, version_ref FROM {id};");
    let rows: Vec<LogSourceRow> = exec
        .smart_query(&sql, Vars::new())
        .await
        .ok()?
        .rows(&sql)
        .ok()?;
    rows.into_iter().next()
}

#[tokio::test]
async fn two_projects_with_app_log_get_separate_records_and_offsets() {
    let Some((exec, db_name)) = connect_scratch("wq11t21_split").await else {
        return;
    };

    let acme =
        LogAnalyzer::new_with_project("logs/acme/app.log", "acme", None, Some(exec.clone()), None)
            .await;
    let beta =
        LogAnalyzer::new_with_project("logs/beta/app.log", "beta", None, Some(exec.clone()), None)
            .await;
    assert_ne!(acme.log_file_id, beta.log_file_id);
    assert_ne!(acme.log_source_id, beta.log_source_id);

    let acme_file = read_log_file(exec.as_ref(), &acme.log_file_id)
        .await
        .expect("acme log_file");
    assert_eq!(acme_file.path.as_deref(), Some("logs/acme/app.log"));
    assert_eq!(acme_file.file_name.as_deref(), Some("app.log"));
    assert!(acme_file.log_source.is_some());
    let beta_file = read_log_file(exec.as_ref(), &beta.log_file_id)
        .await
        .expect("beta log_file");
    assert_eq!(beta_file.path.as_deref(), Some("logs/beta/app.log"));

    let acme_source = read_log_source(exec.as_ref(), &acme.log_source_id)
        .await
        .expect("acme log_source");
    assert_eq!(acme_source.project_key.as_deref(), Some("acme"));
    assert_eq!(acme_source.source_id.as_deref(), Some("app"));
    assert_eq!(acme_source.version_ref, None, "T2.2 acquires the version");
    let beta_source = read_log_source(exec.as_ref(), &beta.log_source_id)
        .await
        .expect("beta log_source");
    assert_eq!(beta_source.project_key.as_deref(), Some("beta"));

    // Independent tailer offsets.
    acme.update_offset(4096).await;
    beta.update_offset(1024).await;
    assert_eq!(acme.get_offset().await, 4096);
    assert_eq!(beta.get_offset().await, 1024);

    cleanup(exec.as_ref(), &db_name).await;
}

#[tokio::test]
async fn has_log_edge_is_idempotent() {
    let Some((exec, db_name)) = connect_scratch("wq11t21_edge").await else {
        return;
    };
    let first =
        LogAnalyzer::new_with_project("logs/acme/app.log", "acme", None, Some(exec.clone()), None)
            .await;
    // A second construction used to add another random-id edge.
    let _second =
        LogAnalyzer::new_with_project("logs/acme/app.log", "acme", None, Some(exec.clone()), None)
            .await;

    let sql = format!(
        "SELECT count() AS n FROM has_log WHERE in = project:⟨acme⟩ AND out = {} GROUP ALL;",
        first.log_file_id
    );
    let rows: Vec<CountRow> = exec
        .smart_query(&sql, Vars::new())
        .await
        .expect("count has_log")
        .rows(&sql)
        .expect("count rows");
    assert_eq!(
        rows.first().and_then(|row| row.n).map(I64::get),
        Some(1),
        "one deterministic edge per (project, log_file)"
    );

    cleanup(exec.as_ref(), &db_name).await;
}

#[tokio::test]
async fn legacy_basename_row_is_preserved_and_offset_is_adopted() {
    let Some((exec, db_name)) = connect_scratch("wq11t21_legacy").await else {
        return;
    };
    // Seed the pre-T2.1 record: basename id, path of the acme file.
    exec.smart_query(
        "UPSERT log_file:⟨app_log⟩ SET path = $path, project = project:⟨acme⟩, \
         offset = 999, tokens_used = 12;",
        vars([("path", "logs/acme/app.log")]),
    )
    .await
    .expect("seed legacy row");

    let acme =
        LogAnalyzer::new_with_project("logs/acme/app.log", "acme", None, Some(exec.clone()), None)
            .await;
    assert_ne!(
        acme.log_file_id,
        format_record_id(schema::names::LOG_FILE, &sanitize_id("app.log")),
        "the new identity must not reuse the basename record"
    );
    let new_file = read_log_file(exec.as_ref(), &acme.log_file_id)
        .await
        .expect("new log_file");
    assert_eq!(
        new_file.offset.map(I64::get),
        Some(999),
        "the legacy offset is adopted when the path matches"
    );
    assert_eq!(new_file.tokens_used.map(I64::get), Some(12));
    assert!(new_file.log_source.is_some());

    // The legacy row is untouched (read-only migration).
    let legacy = read_log_file(exec.as_ref(), "log_file:⟨app_log⟩")
        .await
        .expect("legacy row");
    assert_eq!(legacy.path.as_deref(), Some("logs/acme/app.log"));
    assert_eq!(legacy.offset.map(I64::get), Some(999));
    assert_eq!(legacy.tokens_used.map(I64::get), Some(12));
    assert!(legacy.log_source.is_none(), "no rewrite of the old record");

    // Another project's app.log must not inherit acme's offset.
    let beta =
        LogAnalyzer::new_with_project("logs/beta/app.log", "beta", None, Some(exec.clone()), None)
            .await;
    let beta_file = read_log_file(exec.as_ref(), &beta.log_file_id)
        .await
        .expect("beta log_file");
    assert_eq!(
        beta_file.offset.map(I64::get),
        None,
        "a different path never adopts the legacy offset"
    );
    assert_eq!(beta.get_offset().await, 0);

    cleanup(exec.as_ref(), &db_name).await;
}

#[tokio::test]
async fn ingest_identity_is_unchanged_and_links_a_log_source() {
    let Some((exec, db_name)) = connect_scratch("wq11t21_ingest").await else {
        return;
    };
    let analyzer = LogAnalyzer::new_with_project(
        "logs/_ingest/acme_api/orders.log/2026-11-17.log",
        "",
        None,
        Some(exec.clone()),
        None,
    )
    .await;
    assert_eq!(analyzer.project, "acme_api");
    assert_eq!(
        analyzer.log_file_id,
        format_record_id(
            schema::names::LOG_FILE,
            &sanitize_id("acme_api__orders.log__2026-11-17.log")
        ),
        "T1.3 _ingest offsets must survive the re-key"
    );
    let source = read_log_source(exec.as_ref(), &analyzer.log_source_id)
        .await
        .expect("log_source");
    assert_eq!(source.project_key.as_deref(), Some("acme_api"));
    assert_eq!(source.source_id.as_deref(), Some("orders.log"));

    // A same-day file of a different source stays independent.
    let billing = LogAnalyzer::new_with_project(
        "logs/_ingest/acme_api/billing.log/2026-11-17.log",
        "",
        None,
        Some(exec.clone()),
        None,
    )
    .await;
    assert_ne!(analyzer.log_file_id, billing.log_file_id);
    assert_ne!(analyzer.log_source_id, billing.log_source_id);

    cleanup(exec.as_ref(), &db_name).await;
}
