//! WQ-10 T2.2 — worker gating and duty leases on a live store.
//!
//! Proves the exit criteria: two runtimes on one store never run the same
//! duty; the loser starts no worker; after the owner stops, the next runtime
//! takes the duties over. The legacy path (`runtime.leases.enabled=false`)
//! keeps every duty and creates no peer row.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). One scratch database per test, removed at the end. With
//! `IBIS_LIVE_REQUIRED=1` an unreachable server fails instead of skipping.

use std::sync::Arc;

use ibis_core::config::{Config, RuntimeRole};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::runtime::{self, CONSOLIDATION_DUTY, NOTIFICATIONS_DUTY};
use ibis_server::topology::TopologyRuntime;
use tokio_util::sync::CancellationToken;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_wq10";

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("wq10t22_{}", uuid::Uuid::new_v4().simple());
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
    Some((Arc::new(exec) as Arc<dyn Executor>, db_name))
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
    cfg.runtime.leases.lease_secs = 30;
    cfg.runtime.leases.heartbeat_secs = 10;
    cfg
}

#[tokio::test]
async fn two_runtimes_never_own_the_same_duty_and_take_over_after_stop() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let cfg = leased_config();
    let shutdown_a = CancellationToken::new();
    let shutdown_b = CancellationToken::new();
    let a = TopologyRuntime::start_with_owner(
        &cfg,
        Some(exec.clone()),
        shutdown_a.clone(),
        Some("wq10t22-a".to_string()),
    )
    .await;
    let b = TopologyRuntime::start_with_owner(
        &cfg,
        Some(exec.clone()),
        shutdown_b.clone(),
        Some("wq10t22-b".to_string()),
    )
    .await;

    assert_eq!(a.plan().role, RuntimeRole::All);
    for duty in runtime::WORKER_DUTIES {
        assert!(a.owns_duty(duty), "A must own {duty}");
        assert!(!b.owns_duty(duty), "B must not own {duty}");
        assert!(
            a.worker_token(duty, &shutdown_a).is_some(),
            "A token {duty}"
        );
        assert!(
            b.worker_token(duty, &shutdown_b).is_none(),
            "B must not start {duty}"
        );
    }
    assert!(a.peer_id().is_some());
    assert!(b.peer_id().is_some());
    let peers = runtime::list(exec.as_ref()).await.expect("peer list");
    assert_eq!(peers.len(), 2, "both peers are registered");
    let lease = a
        .lease(CONSOLIDATION_DUTY)
        .await
        .expect("consolidation lease");
    assert_eq!(lease.owner, a.plan().owner);
    assert!(lease.epoch >= 0);

    // A graceful stop releases the duties and removes the peer.
    a.shutdown().await;
    let peers = runtime::list(exec.as_ref()).await.expect("peer list");
    assert_eq!(peers.len(), 1, "A deregistered");
    let released = b
        .lease(CONSOLIDATION_DUTY)
        .await
        .expect("lease row stays after release");
    assert_eq!(released.owner, a.plan().owner, "release keeps the row");
    assert!(
        b.worker_token(CONSOLIDATION_DUTY, &shutdown_b).is_none(),
        "B still does not hold the lease"
    );

    // A third runtime takes over immediately (the release set expires_at=now).
    let shutdown_c = CancellationToken::new();
    let c = TopologyRuntime::start_with_owner(
        &cfg,
        Some(exec.clone()),
        shutdown_c.clone(),
        Some("wq10t22-c".to_string()),
    )
    .await;
    for duty in runtime::WORKER_DUTIES {
        assert!(c.owns_duty(duty), "C must take over {duty}");
        assert!(c.worker_token(duty, &shutdown_c).is_some());
    }
    let lease = c
        .lease(NOTIFICATIONS_DUTY)
        .await
        .expect("notifications lease");
    assert_eq!(lease.owner, c.plan().owner);
    assert!(lease.epoch >= 1, "takeover increments the fencing epoch");

    c.shutdown().await;
    b.shutdown().await;
    drop_scratch(exec.as_ref(), &db_name).await;
}

#[tokio::test]
async fn legacy_and_mcp_roles_do_not_register_or_start_duties() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };

    // Legacy: leases off, role all -> every duty starts, no peer row.
    let mut legacy = Config::default();
    legacy.runtime.role = "all".to_string();
    let shutdown = CancellationToken::new();
    let runtime = TopologyRuntime::start(&legacy, Some(exec.clone()), shutdown.clone()).await;
    assert!(runtime.peer_id().is_none(), "legacy creates no peer row");
    for duty in runtime::WORKER_DUTIES {
        assert!(runtime.owns_duty(duty), "{duty}");
        assert!(runtime.worker_token(duty, &shutdown).is_some());
    }
    assert!(runtime.ingest_token(&shutdown).is_some());
    runtime.shutdown().await;

    // role=mcp: no worker duty, no log watcher, still no peer (leases off).
    let mut mcp = Config::default();
    mcp.runtime.role = "mcp".to_string();
    let shutdown = CancellationToken::new();
    let runtime = TopologyRuntime::start(&mcp, Some(exec.clone()), shutdown.clone()).await;
    for duty in runtime::WORKER_DUTIES {
        assert!(!runtime.owns_duty(duty), "{duty}");
        assert!(runtime.worker_token(duty, &shutdown).is_none());
    }
    assert!(runtime.ingest_token(&shutdown).is_none());
    runtime.shutdown().await;

    drop_scratch(exec.as_ref(), &db_name).await;
}
