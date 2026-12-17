//! WQ-10 T2.1 — `runtime` peer registry + duty lease (live evidence).
//!
//! Two real `SurrealDbExecutor` clients on one shared SurrealDB 4.0.0
//! (`IBIS_SPIKE_SURREAL_URL`, default `ws://127.0.0.1:38000`, root/root), one
//! scratch database per test removed at the end. With `IBIS_LIVE_REQUIRED=1`
//! an unreachable server FAILS instead of skipping (same contract as
//! `schema_owner_live.rs`).
//!
//! Run:
//! ```text
//! $env:IBIS_LIVE_REQUIRED='1'
//! cargo test -p ibis-db --test runtime_live -- --nocapture --test-threads=1
//! ```

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use ibis_db::bootstrap::{bootstrap_schema, BootstrapOptions};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::lease;
use ibis_db::runtime::{self, RuntimeRegistration};
use ibis_db::{migrate, schema};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";

fn live_url() -> String {
    std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string())
}

fn live_required() -> bool {
    std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1")
}

async fn connect_scratch(prefix: &str) -> Option<(SurrealDbExecutor, String)> {
    let db_name = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
    match SurrealDbExecutor::connect(&live_url(), NS, &db_name, "root", "root").await {
        Ok(exec) => Some((exec, db_name)),
        Err(err) => {
            if live_required() {
                panic!("IBIS_LIVE_REQUIRED=1 but SurrealDB is unreachable: {err}");
            }
            eprintln!("[WQ10-T21] live: SurrealDB not reachable ({err}), skipping");
            None
        }
    }
}

async fn cleanup(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn registration(
    host: &str,
    pid: i64,
    roles: &[&str],
    capabilities: &[&str],
) -> RuntimeRegistration {
    RuntimeRegistration::new(
        // WQ-10 T2.4: `owner_id()` is one value per process (the peer row and
        // the leases share it). This live test registers two peers in one
        // process, so it injects a distinct owner per host/pid.
        format!("{host}:{pid}:wq10t21"),
        host,
        pid,
        env!("CARGO_PKG_VERSION"),
        roles.iter().map(|role| (*role).to_string()).collect(),
        capabilities
            .iter()
            .map(|capability| (*capability).to_string())
            .collect(),
    )
}

#[tokio::test]
async fn peers_register_heartbeat_list_and_leave() {
    let Some((exec, db_name)) = connect_scratch("wq10t21_peers").await else {
        return;
    };
    runtime::ensure_table(&exec).await.expect("runtime table");

    let alpha = registration("alpha", 100, &["worker"], &["worker"]);
    let beta = registration("beta", 200, &["mcp"], &["mcp", "ingest"]);
    let alpha_id = runtime::peer_id(&alpha.owner).expect("alpha id");
    let beta_id = runtime::peer_id(&beta.owner).expect("beta id");

    let peer = runtime::register(&exec, &alpha)
        .await
        .expect("register alpha");
    assert_eq!(peer.id, alpha_id);
    assert_eq!(peer.host, "alpha");
    assert_eq!(peer.pid, 100);
    assert_eq!(peer.roles, vec!["worker"]);
    assert!(peer.started_at.is_some(), "the DDL stamps started_at");
    assert!(peer.last_seen.is_some());

    runtime::register(&exec, &beta)
        .await
        .expect("register beta");

    let peers = runtime::list(&exec).await.expect("list peers");
    let ids: BTreeSet<&str> = peers.iter().map(|peer| peer.id.as_str()).collect();
    assert_eq!(ids, BTreeSet::from([alpha_id.as_str(), beta_id.as_str()]));
    let beta_peer = peers
        .iter()
        .find(|peer| peer.id == beta_id)
        .expect("beta listed");
    assert_eq!(beta_peer.capabilities, vec!["mcp", "ingest"]);

    assert!(
        runtime::heartbeat(&exec, &alpha_id)
            .await
            .expect("heartbeat"),
        "a registered peer refreshes last_seen"
    );
    let missing = runtime::peer_id("missing:1:abcd1234").expect("missing id");
    assert!(
        !runtime::heartbeat(&exec, &missing)
            .await
            .expect("heartbeat missing"),
        "an absent peer is not an error, just false"
    );

    assert!(
        runtime::deregister(&exec, &alpha_id)
            .await
            .expect("deregister"),
        "a graceful stop removes the row"
    );
    assert!(runtime::read(&exec, &alpha_id)
        .await
        .expect("read alpha")
        .is_none());
    assert!(
        !runtime::deregister(&exec, &alpha_id)
            .await
            .expect("deregister twice"),
        "a second stop is a no-op"
    );
    let peers = runtime::list(&exec).await.expect("list after leave");
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].id, beta_id);

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn stale_peers_are_pruned() {
    let Some((exec, db_name)) = connect_scratch("wq10t21_prune").await else {
        return;
    };
    runtime::ensure_table(&exec).await.expect("runtime table");

    let live = registration("live-host", 1, &["worker"], &[]);
    let dead = registration("dead-host", 2, &["worker"], &[]);
    let live_id = runtime::peer_id(&live.owner).expect("live id");
    let dead_id = runtime::peer_id(&dead.owner).expect("dead id");
    runtime::register(&exec, &live)
        .await
        .expect("register live");
    runtime::register(&exec, &dead)
        .await
        .expect("register dead");

    // Seed the crash signature: last_seen two minutes in the past.
    exec.execute(&format!(
        "UPDATE {dead_id} SET last_seen = time::now() - 120s;"
    ))
    .await
    .expect("age the dead peer");

    let removed = runtime::prune_stale(&exec, 60).await.expect("prune");
    assert_eq!(removed, 1, "only the stale peer is removed");
    let peers = runtime::list(&exec).await.expect("list");
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].id, live_id);

    let err = runtime::prune_stale(&exec, 0)
        .await
        .expect_err("zero would delete everything");
    assert!(err.to_string().contains("greater than zero"), "{err}");

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn worker_duty_lease_takeover_is_fenced_by_epoch() {
    let Some((exec, db_name)) = connect_scratch("wq10t21_lease").await else {
        return;
    };
    let second = SurrealDbExecutor::connect(&live_url(), NS, &db_name, "root", "root")
        .await
        .expect("second client");
    lease::ensure_table(&exec).await.expect("lease table");
    let duty = runtime::CONSOLIDATION_DUTY;

    let first = lease::acquire(&exec, duty, "worker-a", 30)
        .await
        .expect("acquire a")
        .expect("a owns the duty");
    assert!(
        lease::acquire(&second, duty, "worker-b", 30)
            .await
            .expect("acquire b")
            .is_none(),
        "a live duty is not stolen"
    );

    // Expire A's lease (the DB clock is the only authority).
    exec.execute(&format!(
        "UPDATE {} SET expires_at = time::now() - 1s;",
        lease::record_id(duty).expect("duty id")
    ))
    .await
    .expect("expire the lease");

    let taken = lease::acquire(&second, duty, "worker-b", 30)
        .await
        .expect("takeover")
        .expect("b takes over");
    assert_eq!(taken.owner, "worker-b");
    assert_eq!(taken.epoch, first.epoch + 1, "every acquisition fences");

    assert!(
        !lease::heartbeat(&exec, duty, "worker-a", first.epoch, 30)
            .await
            .expect("stale heartbeat"),
        "the stale owner cannot renew"
    );
    assert!(
        lease::heartbeat(&second, duty, "worker-b", taken.epoch, 30)
            .await
            .expect("live heartbeat"),
        "the new owner renews"
    );
    assert!(
        !lease::release(&exec, duty, "worker-a", first.epoch)
            .await
            .expect("stale release"),
        "the stale owner cannot release the new lease"
    );
    assert!(
        lease::release(&second, duty, "worker-b", taken.epoch)
            .await
            .expect("live release"),
        "the owner releases"
    );

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn legacy_bootstrap_does_not_create_runtime_tables() {
    let Some((exec, db_name)) = connect_scratch("wq10t21_legacy").await else {
        return;
    };
    let exec = Arc::new(exec);
    let options = BootstrapOptions {
        leases_enabled: false,
        schema_owner: true,
        lease_secs: 30,
        heartbeat_secs: 10,
        embedding_dimension: schema::EMBEDDING_DIMENSION,
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        owner_wait: Duration::from_secs(60),
        poll_interval: Duration::from_millis(100),
        owner: None,
    };
    let report = bootstrap_schema(exec.clone(), &options)
        .await
        .expect("legacy bootstrap");
    assert_eq!(report.migration_version, Some(migrate::latest_version()));

    let info = exec.execute("INFO FOR DB;").await.expect("info for db");
    let rendered = format!("{:?}", info.first());
    for table in [runtime::TABLE, lease::TABLE] {
        assert!(
            !rendered.contains(table),
            "the legacy path must not create {table}: {rendered}"
        );
    }

    // Opting in creates the registry; the table is additive.
    runtime::ensure_table(exec.as_ref())
        .await
        .expect("opt-in table");
    let registration = registration("legacy-host", 7, &["worker"], &[]);
    runtime::register(exec.as_ref(), &registration)
        .await
        .expect("register after opt-in");
    assert_eq!(runtime::list(exec.as_ref()).await.expect("list").len(), 1);

    cleanup(exec.as_ref(), &db_name).await;
}
