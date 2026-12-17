//! WQ-10 T1.2 — schema/migration owner lease + version gate (live evidence).
//!
//! Two real `SurrealDbExecutor` clients on one shared SurrealDB 4.0.0
//! (`IBIS_SPIKE_SURREAL_URL`, default `ws://127.0.0.1:38000`, root/root), one
//! scratch database per test removed at the end. With `IBIS_LIVE_REQUIRED=1`
//! an unreachable server FAILS instead of skipping (same contract as
//! `crates/ibis-db/tests/live_surreal.rs`).
//!
//! No embedded sidecar is started: every test uses the external server.
//!
//! Run:
//! ```text
//! $env:IBIS_LIVE_REQUIRED='1'
//! cargo test -p ibis-db --test schema_owner_live -- --nocapture --test-threads=1
//! ```

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use ibis_db::bootstrap::{bootstrap_schema, BootstrapOptions, SchemaRole};
use ibis_db::executor::{Executor, QueryOutcome, SurrealDbExecutor, Vars};
use ibis_db::lease;
use ibis_db::migrate;
use ibis_db::{schema, DbError};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
/// The schema default dimension (HNSW/DiskANN indexes are fixed at first boot).
const DIM: usize = 768;
/// Marker DDL: exactly one `init_schema` pass issues it (it appears once in
/// `schema::INIT_STATEMENTS`, before the DiskANN block).
const SCHEMA_MARKER: &str = "DEFINE TABLE IF NOT EXISTS repo SCHEMAFULL;";

// ---------------------------------------------------------------------------
// Live server plumbing
// ---------------------------------------------------------------------------

fn live_url() -> String {
    std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string())
}

fn live_required() -> bool {
    std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1")
}

/// Connects to the shared dev server and selects a fresh scratch database.
/// Returns `None` when the server is unreachable (test skips) unless
/// `IBIS_LIVE_REQUIRED=1`, which turns the skip into a hard failure.
async fn connect_scratch(prefix: &str) -> Option<(SurrealDbExecutor, String)> {
    let db_name = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
    match SurrealDbExecutor::connect(&live_url(), NS, &db_name, "root", "root").await {
        Ok(exec) => Some((exec, db_name)),
        Err(err) => {
            if live_required() {
                panic!("IBIS_LIVE_REQUIRED=1 but SurrealDB is unreachable: {err}");
            }
            eprintln!("[WQ10-T12] live: SurrealDB not reachable ({err}), skipping");
            None
        }
    }
}

/// A second, independent connection to the same scratch database.
async fn connect_same(db_name: &str) -> SurrealDbExecutor {
    SurrealDbExecutor::connect(&live_url(), NS, db_name, "root", "root")
        .await
        .expect("second client connection")
}

async fn cleanup(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn options(client_version: &str, owner: &str) -> BootstrapOptions {
    BootstrapOptions {
        leases_enabled: true,
        schema_owner: true,
        lease_secs: 30,
        heartbeat_secs: 10,
        embedding_dimension: DIM,
        client_version: client_version.to_string(),
        owner_wait: Duration::from_secs(60),
        // Snappier than the 250 ms production default: the two-client test
        // waits for the other client's full `init_schema` pass.
        poll_interval: Duration::from_millis(100),
        // The production owner id is one value per process; this live test
        // runs two clients in one process, so it injects distinct ids.
        owner: Some(owner.to_string()),
    }
}

/// Counts `init_schema` passes: the marker DDL is issued exactly once per
/// `schema::init_schema_with_dimension` call.
struct CountingExecutor {
    inner: Arc<dyn Executor>,
    schema_inits: Arc<AtomicUsize>,
}

#[async_trait]
impl Executor for CountingExecutor {
    async fn execute(&self, sql: &str) -> Result<QueryOutcome, DbError> {
        if sql.trim() == SCHEMA_MARKER {
            self.schema_inits.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.execute(sql).await
    }

    async fn smart_query(&self, sql: &str, vars: Vars) -> Result<QueryOutcome, DbError> {
        self.inner.smart_query(sql, vars).await
    }
}

// ---------------------------------------------------------------------------
// 1. Two clients on an empty DB: one owner applies the schema, both proceed.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn two_clients_bootstrap_once_and_both_proceed() {
    let Some((exec_a, db_name)) = connect_scratch("wq10t12_two").await else {
        return;
    };
    let exec_b = connect_same(&db_name).await;

    let inits = Arc::new(AtomicUsize::new(0));
    let a: Arc<dyn Executor> = Arc::new(CountingExecutor {
        inner: Arc::new(exec_a),
        schema_inits: inits.clone(),
    });
    let b: Arc<dyn Executor> = Arc::new(CountingExecutor {
        inner: Arc::new(exec_b),
        schema_inits: inits.clone(),
    });

    let opts_a = options("0.2.0", "wq10t12-a");
    let opts_b = options("0.2.0", "wq10t12-b");
    let (report_a, report_b) = tokio::join!(
        bootstrap_schema(a.clone(), &opts_a),
        bootstrap_schema(b.clone(), &opts_b)
    );
    let report_a = report_a.expect("client A bootstraps");
    let report_b = report_b.expect("client B bootstraps");

    assert_eq!(
        inits.load(Ordering::SeqCst),
        1,
        "exactly one init_schema pass (A={:?}, B={:?})",
        report_a.role,
        report_b.role
    );
    assert!(
        matches!(
            (report_a.role, report_b.role),
            (SchemaRole::Owner, SchemaRole::Reader) | (SchemaRole::Reader, SchemaRole::Owner)
        ),
        "one owner and one reader, got {:?} / {:?}",
        report_a.role,
        report_b.role
    );
    assert_eq!(report_a.dimension, DIM);
    assert_eq!(report_b.dimension, DIM);

    // The store is at the head of the shipped history and carries the
    // dimension and the version gate the owner recorded.
    assert_eq!(
        migrate::current_version(a.as_ref())
            .await
            .expect("current version"),
        migrate::latest_version()
    );
    assert_eq!(
        schema::read_store_dimension(a.as_ref())
            .await
            .expect("store dimension"),
        Some(DIM)
    );
    assert_eq!(
        migrate::read_min_client_version(a.as_ref())
            .await
            .expect("min client version"),
        Some("0.2.0".to_string())
    );

    // Both clients proceed: each can write and read the bootstrapped schema.
    for (label, exec) in [("a", &a), ("b", &b)] {
        exec.execute(&format!(
            "CREATE memory:⟨t12_{label}⟩ SET content = 'client {label}';"
        ))
        .await
        .expect("client writes after the bootstrap");
        let rows = exec
            .execute("SELECT count() AS total FROM memory GROUP ALL;")
            .await
            .expect("client reads after the bootstrap");
        assert!(rows.first().is_some(), "client {label} must read");
    }

    // The owner released its lease: the record is still there (last owner) but
    // it is already expired, so a later boot can take over immediately.
    let lease = lease::read(a.as_ref(), lease::SCHEMA_DUTY)
        .await
        .expect("lease read")
        .expect("lease record");
    assert!(!lease.owner.is_empty());

    cleanup(a.as_ref(), &db_name).await;
}

// ---------------------------------------------------------------------------
// 2. An expired lease is taken over with an epoch increment.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn expired_lease_is_taken_over_with_epoch_increment() {
    let Some((exec, db_name)) = connect_scratch("wq10t12_takeover").await else {
        return;
    };
    lease::ensure_table(&exec).await.expect("lease table");
    exec.execute(
        "CREATE runtime_lease:⟨schema⟩ SET owner = 'dead-client', epoch = 5, \
         expires_at = time::now() - 10s, heartbeat_at = time::now() - 20s;",
    )
    .await
    .expect("seed an expired lease");

    let acquired = lease::acquire(&exec, lease::SCHEMA_DUTY, "live-client", 30)
        .await
        .expect("acquire")
        .expect("an expired lease must be acquirable");
    assert_eq!(acquired.owner, "live-client");
    assert_eq!(acquired.epoch, 6, "every acquisition increments the epoch");
    assert!(
        acquired.expires_at.is_some(),
        "acquire refreshes expires_at from the DB clock"
    );

    let read = lease::read(&exec, lease::SCHEMA_DUTY)
        .await
        .expect("read")
        .expect("lease record");
    assert_eq!(read.owner, "live-client");
    assert_eq!(read.epoch, 6);

    // A live lease is not acquirable by someone else.
    assert!(
        lease::acquire(&exec, lease::SCHEMA_DUTY, "other-client", 30)
            .await
            .expect("contended acquire")
            .is_none(),
        "a live lease must not be stolen"
    );

    cleanup(&exec, &db_name).await;
}

// ---------------------------------------------------------------------------
// 3. Heartbeat fencing: stale owner and stale epoch both match zero rows.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn heartbeat_fences_stale_owner_and_epoch() {
    let Some((exec, db_name)) = connect_scratch("wq10t12_heartbeat").await else {
        return;
    };
    lease::ensure_table(&exec).await.expect("lease table");
    let lease = lease::acquire(&exec, lease::SCHEMA_DUTY, "owner-a", 30)
        .await
        .expect("acquire")
        .expect("fresh lease");

    // Stale owner: someone else's heartbeat must not renew the lease.
    assert!(
        !lease::heartbeat(&exec, lease::SCHEMA_DUTY, "owner-b", lease.epoch, 30)
            .await
            .expect("stale owner heartbeat"),
        "a foreign owner must match zero rows"
    );
    // Stale epoch: the same owner with an old fencing token must not renew.
    assert!(
        !lease::heartbeat(&exec, lease::SCHEMA_DUTY, "owner-a", lease.epoch + 1, 30)
            .await
            .expect("stale epoch heartbeat"),
        "a stale epoch must match zero rows"
    );
    // The live owner+epoch still renews.
    assert!(
        lease::heartbeat(&exec, lease::SCHEMA_DUTY, "owner-a", lease.epoch, 30)
            .await
            .expect("live heartbeat"),
        "the current owner must renew"
    );

    // Release is fenced the same way.
    assert!(
        !lease::release(&exec, lease::SCHEMA_DUTY, "owner-a", lease.epoch + 1)
            .await
            .expect("stale release"),
        "a stale release must match zero rows"
    );
    assert!(
        lease::release(&exec, lease::SCHEMA_DUTY, "owner-a", lease.epoch)
            .await
            .expect("release"),
        "the current owner releases"
    );

    // After the release the next acquisition gets the next epoch.
    let next = lease::acquire(&exec, lease::SCHEMA_DUTY, "owner-b", 30)
        .await
        .expect("take the released lease")
        .expect("released lease is immediately acquirable");
    assert_eq!(next.epoch, lease.epoch + 1);

    cleanup(&exec, &db_name).await;
}

// ---------------------------------------------------------------------------
// 4. Version gate: an old client is refused, explicitly and actionably.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn version_gate_rejects_an_old_client() {
    let Some((exec, db_name)) = connect_scratch("wq10t12_gate").await else {
        return;
    };
    let exec = Arc::new(exec);
    let report = bootstrap_schema(exec.clone(), &options("0.3.0", "wq10t12-version"))
        .await
        .expect("the new client bootstraps");
    assert_eq!(report.role, SchemaRole::Owner);

    // A second client, same store, older build.
    let old = Arc::new(connect_same(&db_name).await);
    let err = bootstrap_schema(old.clone(), &options("0.1.0", "wq10t12-old"))
        .await
        .expect_err("the old client must be refused");
    match &err {
        DbError::ClientVersionTooOld { client, min } => {
            assert_eq!(client, "0.1.0");
            assert_eq!(min, "0.3.0");
        }
        other => panic!("expected ClientVersionTooOld, got {other:?}"),
    }
    let message = err.to_string();
    assert!(
        message.contains("0.1.0") && message.contains("0.3.0") && message.contains("upgrade"),
        "the refusal must be actionable: {message}"
    );

    // The refused client did not touch the gate or the migration head.
    assert_eq!(
        migrate::read_min_client_version(old.as_ref())
            .await
            .expect("min client version"),
        Some("0.3.0".to_string())
    );
    assert_eq!(
        migrate::current_version(old.as_ref())
            .await
            .expect("current version"),
        migrate::latest_version()
    );

    cleanup(exec.as_ref(), &db_name).await;
}

// ---------------------------------------------------------------------------
// 5. Leases disabled: today's path, no version gate, no lease table.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn leases_disabled_keeps_the_legacy_path_without_a_gate() {
    let Some((exec, db_name)) = connect_scratch("wq10t12_legacy").await else {
        return;
    };
    let exec = Arc::new(exec);
    let mut opts = options("0.2.0", "wq10t12-single");
    opts.leases_enabled = false;

    let report = bootstrap_schema(exec.clone(), &opts)
        .await
        .expect("legacy bootstrap");
    assert_eq!(report.role, SchemaRole::Legacy);
    assert_eq!(report.dimension, DIM);
    assert_eq!(report.migration_version, Some(migrate::latest_version()));
    assert_eq!(
        schema::read_store_dimension(exec.as_ref())
            .await
            .expect("store dimension"),
        Some(DIM)
    );
    // Embedded behavior unchanged: no gate is recorded.
    assert_eq!(
        migrate::read_min_client_version(exec.as_ref())
            .await
            .expect("min client version"),
        None,
        "the legacy path must not write min_client_version"
    );

    // The lease table is never created on the legacy path.
    let info = exec.execute("INFO FOR DB;").await.expect("info for db");
    let rendered = format!("{:?}", info.first());
    assert!(
        !rendered.contains(lease::TABLE),
        "the legacy path must not create {}: {rendered}",
        lease::TABLE
    );

    cleanup(exec.as_ref(), &db_name).await;
}

// ---------------------------------------------------------------------------
// 6. schema_owner=false: an explicit opt-out of the owner path.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn schema_owner_disabled_falls_back_to_the_legacy_path() {
    let Some((exec, db_name)) = connect_scratch("wq10t12_noowner").await else {
        return;
    };
    let exec = Arc::new(exec);
    let mut opts = options("0.2.0", "wq10t12-single");
    opts.schema_owner = false;

    let report = bootstrap_schema(exec.clone(), &opts)
        .await
        .expect("schema_owner=false bootstraps like today");
    assert_eq!(report.role, SchemaRole::Legacy);
    assert_eq!(report.migration_version, Some(migrate::latest_version()));
    assert_eq!(
        migrate::read_min_client_version(exec.as_ref())
            .await
            .expect("min client version"),
        None
    );

    cleanup(exec.as_ref(), &db_name).await;
}

// ---------------------------------------------------------------------------
// 7. The wait for another owner is bounded: a stalled owner is an error.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_live_owner_that_never_finishes_times_out_the_reader() {
    let Some((exec, db_name)) = connect_scratch("wq10t12_timeout").await else {
        return;
    };
    lease::ensure_table(&exec).await.expect("lease table");
    // A live lease with an empty store: the reader can never verify, and the
    // lease will not expire inside the test window.
    lease::acquire(&exec, lease::SCHEMA_DUTY, "slow-owner", 30)
        .await
        .expect("seed a live lease")
        .expect("lease acquired");
    let exec = Arc::new(exec);

    let mut opts = options("0.2.0", "wq10t12-single");
    opts.owner_wait = Duration::from_millis(300);
    opts.poll_interval = Duration::from_millis(50);
    let err = bootstrap_schema(exec.clone(), &opts)
        .await
        .expect_err("the bounded wait must expire");
    assert!(
        matches!(&err, DbError::SchemaOwnerTimeout { duty, .. } if duty == lease::SCHEMA_DUTY),
        "expected SchemaOwnerTimeout, got {err:?}"
    );
    assert!(
        err.to_string().contains("timed out"),
        "the timeout must be actionable: {err}"
    );

    cleanup(exec.as_ref(), &db_name).await;
}
