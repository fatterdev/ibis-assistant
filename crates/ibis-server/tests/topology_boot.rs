//! WQ-10 T1.1 evidence: `db.mode=remote` boots without a sidecar.
//!
//! The live test uses the shared SurrealDB (`IBIS_SPIKE_SURREAL_URL`, default
//! `ws://127.0.0.1:38000`, root/root) on a scratch database removed at the
//! end. With `IBIS_LIVE_REQUIRED=1` an unreachable server fails the test.
//! The fail-fast/degrade test uses the discard port and needs no server.

use ibis_core::config::Config;
use ibis_db::executor::SurrealDbExecutor;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";

fn remote_cfg(url: &str, required: bool) -> Config {
    let mut cfg = Config::default();
    cfg.db.mode = "remote".into();
    cfg.db.required = required;
    cfg.db_url = url.to_string();
    cfg.db_auto_update = false;
    cfg
}

#[tokio::test]
async fn remote_required_fails_fast_and_optional_degrades() {
    let mut cfg = remote_cfg("ws://127.0.0.1:9", true);
    let err = match ibis_server::assembly::ensure_database_checked(&cfg).await {
        Ok(_) => panic!("required remote DB must fail the boot"),
        Err(err) => err,
    };
    assert!(
        err.contains("db.mode=remote") && err.contains("db.required=true"),
        "error must be actionable, got {err}"
    );

    cfg.db.required = false;
    let (db, process) = ibis_server::assembly::ensure_database_checked(&cfg)
        .await
        .expect("optional remote DB must degrade");
    assert!(db.is_none());
    assert!(process.is_none(), "remote mode never owns a sidecar");
}

#[tokio::test]
#[ignore = "live SurrealDB 4.0.0 required (IBIS_LIVE_REQUIRED=1)"]
async fn remote_mode_connects_without_a_sidecar() {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let probe = SurrealDbExecutor::connect(&url, "ibis_db_tests", "probe", "root", "root").await;
    if probe.is_err() {
        if std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1") {
            panic!("IBIS_LIVE_REQUIRED=1 but SurrealDB is unreachable at {url}");
        }
        eprintln!("live: SurrealDB not reachable at {url}, skipping");
        return;
    }
    drop(probe);

    let db_name = format!("wq10_t1_{}", uuid::Uuid::new_v4().simple());
    let mut cfg = remote_cfg(&url, true);
    cfg.db_namespace = "ibis_db_tests".into();
    cfg.db_database = db_name.clone();
    cfg.db_user = "root".into();
    cfg.db_password = "root".into();

    let (db, process) = ibis_server::assembly::ensure_database_checked(&cfg)
        .await
        .expect("remote DB must connect");
    assert!(process.is_none(), "remote mode must not spawn a sidecar");
    let db = db.expect("executor");
    let outcome = db.execute("RETURN 1;").await.expect("query");
    assert!(outcome.first().is_some(), "remote DB must answer queries");
    let _ = db
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}
