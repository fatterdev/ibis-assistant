//! E16 live task-store tests (SurrealDB 4.0.0 sidecar required).
//!
//! `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`, root/root);
//! scratch database per test, removed at the end. With `IBIS_LIVE_REQUIRED=1`
//! an unreachable server FAILS instead of skipping.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::ids::record_id_to_plain;
use ibis_db::schema;
use ibis_optimization::tasks::{AgentRunParams, TaskCheckpoint, TaskPolicy, TaskStatus};
use ibis_server::tasks::{
    CancelOutcome, CreateOutcome, DbTaskStore, LeaseCheck, NewTask, RecoveryReport, TaskBegin,
    TaskDisplayStatus, TaskRunner, TaskStore,
};
use tokio_util::sync::CancellationToken;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("task_live_{}", uuid::Uuid::new_v4().simple());
    let exec =
        match SurrealDbExecutor::connect(&url, "ibis_db_tests", &db_name, "root", "root").await {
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

/// A second, independent client connection to an existing scratch database —
/// the two-process setup for the A5 cancel fence.
async fn connect_named(db_name: &str) -> Option<Arc<dyn Executor>> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    match SurrealDbExecutor::connect(&url, "ibis_db_tests", db_name, "root", "root").await {
        Ok(exec) => Some(Arc::new(exec) as Arc<dyn Executor>),
        Err(err) => {
            if std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1") {
                panic!("IBIS_LIVE_REQUIRED=1 but the second SurrealDB client failed: {err}");
            }
            eprintln!("live: second SurrealDB client unavailable ({err}), skipping");
            None
        }
    }
}

async fn cleanup(exec: &Arc<dyn Executor>, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn policy() -> TaskPolicy {
    TaskPolicy::new(30, 10, 3, 30)
}

async fn create_task(store: &DbTaskStore) -> String {
    let created = store
        .create_or_get(NewTask::memory_consolidate("proj", 20, 10, "test").unwrap())
        .await
        .expect("create task");
    let row = match created {
        CreateOutcome::Created(row) | CreateOutcome::Existing(row) => row,
    };
    record_id_to_plain(&row.id)
}

#[tokio::test]
async fn claim_reclaim_fencing_and_checkpoint() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    let store = DbTaskStore::new(exec.clone());
    let id = create_task(&store).await;

    let first = store
        .claim(&id, "owner-a", &policy())
        .await
        .expect("claim a")
        .expect("first claim wins");
    assert_eq!(first.lease_epoch, 1);
    assert!(matches!(
        store
            .heartbeat(&id, "owner-a", &policy(), 1)
            .await
            .expect("heartbeat a"),
        LeaseCheck::Alive {
            cancel_requested: false
        }
    ));
    assert!(matches!(
        store
            .checkpoint(
                &id,
                "owner-a",
                1,
                &TaskCheckpoint {
                    items_done: 1,
                    ..Default::default()
                },
            )
            .await
            .expect("checkpoint a"),
        LeaseCheck::Alive {
            cancel_requested: false
        }
    ));

    // A live lease is not claimable by a second owner.
    assert!(store
        .claim(&id, "owner-b", &policy())
        .await
        .expect("claim b")
        .is_none());

    // Expire the lease; B reclaims and the epoch moves.
    exec.execute(&format!(
        "UPDATE {id} SET lease_expires_at = time::now() - 1s;"
    ))
    .await
    .expect("expire lease");
    let second = store
        .claim(&id, "owner-b", &policy())
        .await
        .expect("reclaim b")
        .expect("expired lease is reclaimable");
    assert_eq!(second.lease_epoch, 2);

    // Fencing: A can no longer heartbeat, checkpoint or finish.
    assert!(matches!(
        store
            .heartbeat(&id, "owner-a", &policy(), 1)
            .await
            .expect("stale heartbeat"),
        LeaseCheck::Fenced
    ));
    assert!(matches!(
        store
            .checkpoint(&id, "owner-a", 1, &TaskCheckpoint::default())
            .await
            .expect("stale checkpoint"),
        LeaseCheck::Fenced
    ));

    // The checkpoint written by A survived the reclaim.
    let current = store.get(&id).await.expect("get").expect("row");
    assert_eq!(current.checkpoint.as_ref().map(|cp| cp.items_done), Some(1));

    let final_checkpoint = current.checkpoint.clone().unwrap_or_default();
    assert!(store
        .finish(
            &id,
            "owner-b",
            2,
            TaskStatus::Completed,
            None,
            &final_checkpoint,
        )
        .await
        .expect("finish b"));
    let done = store.get(&id).await.expect("get done").expect("row");
    assert_eq!(done.status, "completed");
    assert_eq!(done.active_key, None);

    // The slot is free again: a new task can be created for the same project.
    assert!(matches!(
        store
            .create_or_get(NewTask::memory_consolidate("proj", 20, 10, "test").unwrap())
            .await
            .expect("create after release"),
        CreateOutcome::Created(_)
    ));

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn recovery_requeues_then_fails_after_max_recoveries() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    let store = DbTaskStore::new(exec.clone());
    let id = create_task(&store).await;

    // Three reclaims (recoveries 1..=3), then the fourth expiry fails.
    for expected in 1..=3 {
        store
            .claim(&id, "owner-a", &policy())
            .await
            .expect("claim")
            .expect("claimable");
        exec.execute(&format!(
            "UPDATE {id} SET lease_expires_at = time::now() - 1s;"
        ))
        .await
        .expect("expire lease");
        let report = store.recover_expired(3).await.expect("recovery");
        assert_eq!(report.requeued, 1, "requeue {expected}");
        let row = store.get(&id).await.expect("get").expect("row");
        assert_eq!(row.status, "queued");
        assert_eq!(row.recoveries, expected);
        assert_eq!(row.active_key.as_deref(), Some("memory_consolidate:proj"));
    }

    store
        .claim(&id, "owner-a", &policy())
        .await
        .expect("claim")
        .expect("claimable");
    exec.execute(&format!(
        "UPDATE {id} SET lease_expires_at = time::now() - 1s;"
    ))
    .await
    .expect("expire lease");
    let report = store.recover_expired(3).await.expect("recovery");
    assert_eq!(report.failed, 1, "out of budget");
    let failed = store.get(&id).await.expect("get").expect("row");
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.error.as_deref(), Some("lease_expired"));
    assert_eq!(failed.active_key, None);
    assert!(failed.recoveries >= 3);

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn shutdown_requeue_resumes_without_a_recovery() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    let store = DbTaskStore::new(exec.clone());
    let id = create_task(&store).await;

    store
        .claim(&id, "owner-a", &policy())
        .await
        .expect("claim")
        .expect("claimable");
    assert!(store.requeue(&id, "owner-a", 1).await.expect("requeue"));
    let queued = store.get(&id).await.expect("get").expect("row");
    assert_eq!(queued.status, "queued");
    assert_eq!(queued.recoveries, 0);
    assert_eq!(
        queued.active_key.as_deref(),
        Some("memory_consolidate:proj")
    );

    let resumed = store
        .claim(&id, "owner-b", &policy())
        .await
        .expect("resume")
        .expect("queued task is claimable");
    assert_eq!(resumed.lease_epoch, 2);

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn prune_terminal_tasks_by_retention() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    let store = DbTaskStore::new(exec.clone());

    let old = create_task(&store).await;
    store
        .claim(&old, "owner-a", &policy())
        .await
        .expect("claim")
        .expect("claimable");
    assert!(store
        .finish(
            &old,
            "owner-a",
            1,
            TaskStatus::Completed,
            None,
            &TaskCheckpoint::default(),
        )
        .await
        .expect("finish old"));
    exec.execute(&format!(
        "UPDATE {old} SET finished_at = time::now() - 60d;"
    ))
    .await
    .expect("age old task");

    let recent = create_task(&store).await;
    store
        .claim(&recent, "owner-a", &policy())
        .await
        .expect("claim")
        .expect("claimable");
    assert!(store
        .finish(
            &recent,
            "owner-a",
            1,
            TaskStatus::Completed,
            None,
            &TaskCheckpoint::default(),
        )
        .await
        .expect("finish recent"));

    assert_eq!(store.prune(30).await.expect("prune"), 1);
    assert!(store.get(&old).await.expect("get old").is_none());
    assert!(store.get(&recent).await.expect("get recent").is_some());

    cleanup(&exec, &db_name).await;
}

/// E16 step 3: the tool's create+claim split answers with the task id and
/// never starts a second pass while the lease is live.
#[tokio::test]
async fn begin_claims_once_and_second_call_is_already_running() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    let store = Arc::new(DbTaskStore::new(exec.clone()));
    let runner = TaskRunner::new(store.clone(), policy(), CancellationToken::new());

    let first = runner
        .begin(NewTask::memory_consolidate("proj", 20, 10, "test").unwrap())
        .await
        .expect("begin");
    let TaskBegin::Claimed(start) = first else {
        panic!("first begin must claim");
    };
    let id = record_id_to_plain(&start.row.id);
    assert!(id.starts_with("task:"));

    let second = runner
        .begin(NewTask::memory_consolidate("proj", 20, 10, "test").unwrap())
        .await
        .expect("second begin");
    match second {
        TaskBegin::AlreadyRunning {
            task_id,
            status,
            attempts,
        } => {
            assert_eq!(task_id, id);
            assert_eq!(status, "running");
            assert_eq!(attempts, 1);
        }
        _ => panic!("second begin must not claim a live lease"),
    }

    // The resource projection serializes the row as JSON.
    let row = store.get(&id).await.expect("get").expect("row");
    let json = serde_json::to_string(&row).expect("task row serializes");
    assert!(json.contains("\"status\":\"running\""));

    cleanup(&exec, &db_name).await;
}

/// WQ-8 S6: the delegated-run checkpoint (`{backend, session_id, turn}` +
/// vendor usage) round-trips through the FLEXIBLE task columns, and a queued
/// agent task cancels terminally without touching the lease protocol.
#[tokio::test]
async fn agent_run_checkpoint_and_cancel_round_trip() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    let store = DbTaskStore::new(exec.clone());

    let dir = tempfile::tempdir().expect("tempdir");
    let params = ibis_optimization::tasks::AgentRunParams {
        backend: "opencode".to_string(),
        model: "test-model".to_string(),
        prompt: "fix the failing test".to_string(),
        cwd: dir.path().display().to_string(),
        repository: String::new(),
        permission: "read_only".to_string(),
        sandbox: false,
        max_turns: 8,
        timeout_secs: 60,
        budget_tokens: Some(10_000),
        fork_from: None,
    };
    let created = store
        .create_or_get(NewTask::agent_run(params, "test").expect("agent task"))
        .await
        .expect("create agent task");
    let row = match created {
        CreateOutcome::Created(row) | CreateOutcome::Existing(row) => row,
    };
    let id = record_id_to_plain(&row.id);
    assert_eq!(row.kind, "agent_run");
    assert_eq!(
        row.params
            .as_ref()
            .and_then(|p| p.agent.as_ref())
            .map(|a| a.backend.as_str()),
        Some("opencode")
    );

    store
        .claim(&id, "owner-a", &policy())
        .await
        .expect("claim")
        .expect("claimable");
    let checkpoint = TaskCheckpoint {
        agent: Some(ibis_optimization::tasks::AgentCheckpoint {
            backend: "opencode".to_string(),
            session_id: "ses-live".to_string(),
            turn: 3,
            usage: Some(ibis_optimization::tasks::AgentUsageRecord {
                requests: 2,
                input_tokens: 120,
                output_tokens: 30,
                quota: "free".to_string(),
                detail: "vendor".to_string(),
            }),
            tool_events: vec!["read(src/lib.rs)".to_string()],
            last_text: "done".to_string(),
            cancelled: false,
        }),
        ..Default::default()
    };
    assert!(matches!(
        store
            .checkpoint(&id, "owner-a", 1, &checkpoint)
            .await
            .expect("checkpoint"),
        LeaseCheck::Alive { .. }
    ));
    let stored = store.get(&id).await.expect("get").expect("row");
    let agent = stored
        .checkpoint
        .and_then(|checkpoint| checkpoint.agent)
        .expect("agent checkpoint");
    assert_eq!(agent.session_id, "ses-live");
    assert_eq!(agent.turn, 3);
    let usage = agent.usage.expect("usage");
    assert_eq!(usage.input_tokens, 120);
    assert_eq!(usage.output_tokens, 30);
    assert_eq!(agent.tool_events, vec!["read(src/lib.rs)".to_string()]);

    // A second repository (different active key) can be cancelled while
    // queued: native terminal `cancelled`, slot released (WQ-8 R6).
    let other = tempfile::tempdir().expect("tempdir 2");
    let mut params = ibis_optimization::tasks::AgentRunParams {
        backend: "opencode".to_string(),
        prompt: "second".to_string(),
        cwd: other.path().display().to_string(),
        ..Default::default()
    };
    params.permission = "deny_all".to_string();
    params.max_turns = 4;
    let queued = store
        .create_or_get(NewTask::agent_run(params, "test").expect("agent task 2"))
        .await
        .expect("create agent task 2");
    let queued_row = match queued {
        CreateOutcome::Created(row) | CreateOutcome::Existing(row) => row,
    };
    let queued_id = record_id_to_plain(&queued_row.id);
    assert!(store
        .cancel_queued(&queued_id)
        .await
        .expect("cancel queued"));
    let cancelled = store.get(&queued_id).await.expect("get").expect("row");
    assert_eq!(cancelled.status, "cancelled");
    assert_eq!(cancelled.error.as_deref(), Some("cancelled"));
    assert_eq!(cancelled.active_key, None);
    // A running/terminal row is not cancelled by the queued path.
    assert!(!store.cancel_queued(&queued_id).await.expect("idempotent"));

    cleanup(&exec, &db_name).await;
}

/// WQ-8 R6 live round-trip: a queued task cancelled before it ever runs lands
/// on the native `cancelled` status (not `failed` + marker), projects as
/// `cancelled` through `tasks/get`'s status decision, and is terminal for
/// claim/finish/recovery/prune.
#[tokio::test]
async fn cancelled_status_is_native_and_terminal() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    // A pre-R6 store reaches the new union through migration 2; on a fresh
    // store the DDL already carries it and the migration is a no-op replay.
    assert_eq!(
        ibis_db::migrate::migrate(exec.as_ref())
            .await
            .expect("migrate"),
        2
    );
    let store = DbTaskStore::new(exec.clone());
    let id = create_task(&store).await;

    assert!(store.cancel_queued(&id).await.expect("cancel queued"));
    let row = store.get(&id).await.expect("get").expect("row");
    assert_eq!(row.status, "cancelled", "native terminal status");
    assert_eq!(row.display_status(), TaskDisplayStatus::Cancelled);
    assert_eq!(
        row.error.as_deref(),
        Some("cancelled"),
        "back-compat marker"
    );
    assert_eq!(row.active_key, None, "the active slot is released");
    assert!(row.finished_at.is_some());

    // Terminal: never claimable, never finishable, never recovered.
    assert!(store
        .claim(&id, "owner-a", &policy())
        .await
        .expect("claim")
        .is_none());
    assert!(!store
        .finish(
            &id,
            "owner-a",
            0,
            TaskStatus::Completed,
            None,
            &TaskCheckpoint::default(),
        )
        .await
        .expect("finish"));
    assert_eq!(
        store.recover_expired(3).await.expect("recovery"),
        RecoveryReport::default(),
        "cancelled is terminal for recovery"
    );
    let after = store.get(&id).await.expect("get").expect("row");
    assert_eq!(after.status, "cancelled");
    assert_eq!(after.lease_epoch, 0, "no recovery touched the row");

    // Prune treats it like every other terminal state.
    exec.execute(&format!("UPDATE {id} SET finished_at = time::now() - 60d;"))
        .await
        .expect("age the cancelled task");
    assert_eq!(store.prune(30).await.expect("prune"), 1);
    assert!(store.get(&id).await.expect("get pruned").is_none());

    cleanup(&exec, &db_name).await;
}

/// WQ-8 A5 live: two independent clients over one database. The foreign client
/// only raises `cancel_requested`; the owner observes it on its fenced
/// heartbeat/checkpoint and finishes the row as `cancelled`. Terminal and
/// unknown ids answer clearly.
#[tokio::test]
async fn cross_process_cancel_fencing() {
    let Some((exec_a, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec_a.as_ref())
        .await
        .expect("init schema");
    let Some(exec_b) = connect_named(&db_name).await else {
        cleanup(&exec_a, &db_name).await;
        return;
    };
    let store_a = DbTaskStore::new(exec_a.clone());
    let store_b = DbTaskStore::new(exec_b.clone());
    let id = create_task(&store_a).await;

    let claimed = store_a
        .claim(&id, "owner-a", &policy())
        .await
        .expect("claim a")
        .expect("claimable");
    assert_eq!(claimed.lease_epoch, 1);
    assert!(!claimed.cancel_requested);

    // B owns no session: it can only raise the durable flag.
    assert!(store_b.request_cancel(&id).await.expect("request cancel"));
    let flagged = store_b.get(&id).await.expect("get").expect("row");
    assert!(flagged.cancel_requested);
    assert_eq!(
        flagged.status, "running",
        "the foreign process never writes the terminal status"
    );
    assert_eq!(
        flagged.display_status(),
        TaskDisplayStatus::Running,
        "the projection keeps running until the owner aborts"
    );

    // A observes the flag through both fenced writes.
    match store_a
        .heartbeat(&id, "owner-a", &policy(), 1)
        .await
        .expect("owner heartbeat")
    {
        LeaseCheck::Alive { cancel_requested } => assert!(cancel_requested),
        LeaseCheck::Fenced => panic!("the owner still holds the lease"),
    }
    match store_a
        .checkpoint(&id, "owner-a", 1, &TaskCheckpoint::default())
        .await
        .expect("owner checkpoint")
    {
        LeaseCheck::Alive { cancel_requested } => assert!(cancel_requested),
        LeaseCheck::Fenced => panic!("the owner still holds the lease"),
    }

    // The owner aborts and finishes terminally.
    assert!(store_a
        .finish(
            &id,
            "owner-a",
            1,
            TaskStatus::Cancelled,
            Some("cancelled: cross-process request"),
            &TaskCheckpoint::default(),
        )
        .await
        .expect("finish cancelled"));
    let done = store_a.get(&id).await.expect("get done").expect("row");
    assert_eq!(done.status, "cancelled");
    assert_eq!(done.display_status(), TaskDisplayStatus::Cancelled);
    assert_eq!(done.active_key, None);

    // Terminal: the flag path is running-only, so a second request is refused.
    assert!(!store_b.request_cancel(&id).await.expect("terminal request"));
    let unknown = "0123456789abcdef0123456789abcdef";
    assert!(!store_b
        .request_cancel(unknown)
        .await
        .expect("unknown request"));

    let runner = TaskRunner::new(
        Arc::new(DbTaskStore::new(exec_b.clone())),
        policy(),
        CancellationToken::new(),
    );
    assert_eq!(
        runner.cancel(&id).await.expect("terminal cancel"),
        CancelOutcome::AlreadyFinished {
            status: "cancelled".into()
        }
    );
    let err = runner.cancel(unknown).await.expect_err("unknown cancel");
    assert!(err.contains("not found"), "{err}");

    // A5 recovery: the owner died with the flag set. Boot recovery terminates
    // the row as cancelled instead of requeueing (and a claim never
    // resurrects it).
    let orphan = store_a
        .create_or_get(NewTask::memory_consolidate("orphan", 20, 10, "test").unwrap())
        .await
        .expect("create orphan");
    let orphan_row = match orphan {
        CreateOutcome::Created(row) | CreateOutcome::Existing(row) => row,
    };
    let orphan_id = record_id_to_plain(&orphan_row.id);
    store_a
        .claim(&orphan_id, "owner-a", &policy())
        .await
        .expect("claim orphan")
        .expect("claimable");
    assert!(store_b
        .request_cancel(&orphan_id)
        .await
        .expect("orphan cancel request"));
    exec_a
        .execute(&format!(
            "UPDATE {orphan_id} SET lease_expires_at = time::now() - 1s;"
        ))
        .await
        .expect("expire the orphan lease");
    // A stale claimer cannot resurrect the cancel-requested lease.
    assert!(store_b
        .claim(&orphan_id, "owner-c", &policy())
        .await
        .expect("orphan claim")
        .is_none());
    let report = store_a.recover_expired(3).await.expect("recovery");
    assert_eq!(report.cancelled, 1, "the pending cancel wins over recovery");
    assert_eq!(report.requeued, 0);
    let orphan_done = store_a
        .get(&orphan_id)
        .await
        .expect("get orphan")
        .expect("row");
    assert_eq!(orphan_done.status, "cancelled");
    assert_eq!(orphan_done.active_key, None);

    cleanup(&exec_a, &db_name).await;
}

/// WQ-8 A5 live fencing: after a takeover the stale owner's heartbeat,
/// checkpoint and finish are all refused; the successor owns the terminal
/// write. This is the cross-process guarantee behind the actionable
/// `LeaseLost` reason.
#[tokio::test]
async fn stale_owner_cannot_finish_after_a_takeover() {
    let Some((exec_a, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec_a.as_ref())
        .await
        .expect("init schema");
    let Some(exec_b) = connect_named(&db_name).await else {
        cleanup(&exec_a, &db_name).await;
        return;
    };
    let store_a = DbTaskStore::new(exec_a.clone());
    let store_b = DbTaskStore::new(exec_b.clone());
    let id = create_task(&store_a).await;

    let first = store_a
        .claim(&id, "owner-a", &policy())
        .await
        .expect("claim a")
        .expect("claimable");
    assert_eq!(first.lease_epoch, 1);
    exec_a
        .execute(&format!(
            "UPDATE {id} SET lease_expires_at = time::now() - 1s;"
        ))
        .await
        .expect("expire the lease");
    let second = store_b
        .claim(&id, "owner-b", &policy())
        .await
        .expect("takeover b")
        .expect("an expired lease is reclaimable");
    assert_eq!(second.lease_epoch, 2);

    // Every stale write is fenced.
    assert!(matches!(
        store_a
            .heartbeat(&id, "owner-a", &policy(), 1)
            .await
            .expect("stale heartbeat"),
        LeaseCheck::Fenced
    ));
    assert!(matches!(
        store_a
            .checkpoint(&id, "owner-a", 1, &TaskCheckpoint::default())
            .await
            .expect("stale checkpoint"),
        LeaseCheck::Fenced
    ));
    assert!(
        !store_a
            .finish(
                &id,
                "owner-a",
                1,
                TaskStatus::Completed,
                None,
                &TaskCheckpoint::default(),
            )
            .await
            .expect("stale finish"),
        "a stale owner must not finish after a takeover"
    );
    // The stale requeue is fenced too (it would otherwise resurrect the task).
    assert!(!store_a
        .requeue(&id, "owner-a", 1)
        .await
        .expect("stale requeue"));
    let still = store_a.get(&id).await.expect("get").expect("row");
    assert_eq!(still.status, "running");
    assert_eq!(still.lease_owner.as_deref(), Some("owner-b"));

    // The successor finishes; the cancelled marker path is not involved.
    assert!(store_b
        .finish(
            &id,
            "owner-b",
            2,
            TaskStatus::Completed,
            None,
            &TaskCheckpoint::default(),
        )
        .await
        .expect("successor finish"));
    assert_eq!(
        store_b.get(&id).await.expect("get").expect("row").status,
        "completed"
    );

    cleanup(&exec_a, &db_name).await;
}

/// WQ-8 A4 live: a queued `agent_run` left by a previous process is
/// re-dispatched by the boot drain, completes through the real
/// `AgentRunPass`, a second drain is a no-op and a cancelled queued task is
/// skipped.
#[tokio::test]
async fn boot_drain_dispatches_queued_agent_runs_once() {
    use ibis_agents::testing::{FakeRunResult, RecordingBackend};
    use ibis_agents::{SessionOutcome, UsageInfo};

    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");

    let vendor = ibis_agents::AgentVendor::Opencode;
    let cfg = Arc::new(agent_config(vendor));
    let backend = Arc::new(RecordingBackend::new(vendor));
    backend.set_run_result(FakeRunResult::Ok(SessionOutcome {
        session_id: "drained".to_string(),
        text: "ok".to_string(),
        turns: 1,
        usage: Some(UsageInfo {
            requests: 1,
            input_tokens: 3,
            output_tokens: 2,
            quota: String::new(),
            detail: String::new(),
            login_mode: String::new(),
        }),
        tool_events: Vec::new(),
    }));
    let registry = Arc::new(ibis_agents::AgentRegistry::with_backends(vec![
        backend.clone() as Arc<dyn ibis_agents::AgentBackend>,
    ]));

    let store = Arc::new(DbTaskStore::new(exec.clone()));
    let runner = Arc::new(TaskRunner::with_runtime(
        store.clone(),
        policy(),
        CancellationToken::new(),
        ibis_server::approvals::ApprovalsQueue::new(Duration::from_secs(5)),
        ibis_server::agent_run::AgentRunControl::new(),
    ));

    let dir = tempfile::tempdir().expect("tempdir");
    let params = AgentRunParams {
        backend: vendor.key().to_string(),
        model: "test-model".to_string(),
        prompt: "drain me".to_string(),
        cwd: dir.path().display().to_string(),
        repository: String::new(),
        permission: "read_only".to_string(),
        sandbox: false,
        max_turns: 8,
        timeout_secs: 30,
        budget_tokens: None,
        fork_from: None,
    };
    let created = store
        .create_or_get(NewTask::agent_run(params, "test").expect("agent task"))
        .await
        .expect("create agent task");
    let row = match created {
        CreateOutcome::Created(row) | CreateOutcome::Existing(row) => row,
    };
    let id = record_id_to_plain(&row.id);
    assert_eq!(row.status, "queued", "created but never claimed");

    // A cancelled queued task (another repository) must be skipped.
    let other_dir = tempfile::tempdir().expect("tempdir 2");
    let cancelled = store
        .create_or_get(
            NewTask::agent_run(
                AgentRunParams {
                    backend: vendor.key().to_string(),
                    prompt: "do not run".to_string(),
                    cwd: other_dir.path().display().to_string(),
                    permission: "read_only".to_string(),
                    max_turns: 4,
                    timeout_secs: 30,
                    ..Default::default()
                },
                "test",
            )
            .expect("agent task 2"),
        )
        .await
        .expect("create agent task 2");
    let cancelled_row = match cancelled {
        CreateOutcome::Created(row) | CreateOutcome::Existing(row) => row,
    };
    let cancelled_id = record_id_to_plain(&cancelled_row.id);
    assert!(store
        .cancel_queued(&cancelled_id)
        .await
        .expect("cancel queued"));

    assert_eq!(
        runner
            .drain_queued_agent_runs_with(cfg.clone(), registry.clone())
            .await,
        1,
        "exactly the one live queued agent_run is dispatched"
    );

    // The detached run completes through the real pass + store.
    let mut status = String::new();
    for _ in 0..500 {
        let row = store.get(&id).await.expect("get").expect("row");
        status = row.status.clone();
        if status != "queued" && status != "running" {
            assert_eq!(row.display_status(), TaskDisplayStatus::Completed);
            let agent = row
                .checkpoint
                .and_then(|checkpoint| checkpoint.agent)
                .expect("agent checkpoint persisted");
            assert_eq!(agent.session_id, "drained");
            assert_eq!(
                agent.usage.expect("usage").total_tokens(),
                5,
                "vendor usage travelled through the drained run"
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(status, "completed", "the drained run completes");
    assert_eq!(backend.sessions_started.load(Ordering::SeqCst), 1);

    // Second drain: nothing queued, no duplicate execution.
    assert_eq!(
        runner.drain_queued_agent_runs_with(cfg, registry).await,
        0,
        "a second drain is a no-op"
    );
    assert_eq!(
        backend.sessions_started.load(Ordering::SeqCst),
        1,
        "the pass ran exactly once"
    );
    let skipped = store
        .get(&cancelled_id)
        .await
        .expect("get cancelled")
        .expect("row");
    assert_eq!(skipped.status, "cancelled", "the cancelled task never ran");
    assert_eq!(skipped.claims, 0, "the cancelled task was never claimed");

    cleanup(&exec, &db_name).await;
}

/// WQ-8 R6/A5 live: a populated **pre-R6** task table (old `task_status`
/// union, rows with real statuses) is upgraded by `init_schema` + migration 2.
/// The statuses survive the `DEFINE TYPE OVERWRITE` dance and the new
/// `cancelled` value is writable afterwards.
#[tokio::test]
async fn pre_r6_store_migrates_statuses_and_accepts_cancelled() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    // Pre-R6 shape: the old union, the task envelope, the status index and two
    // rows whose statuses must survive the migration.
    exec.execute(
        "DEFINE TYPE IF NOT EXISTS task_status AS 'queued' | 'running' | 'completed' | 'failed'; \
         DEFINE TABLE IF NOT EXISTS task SCHEMAFULL; \
         DEFINE FIELD IF NOT EXISTS kind ON TABLE task TYPE string; \
         DEFINE FIELD IF NOT EXISTS status ON TABLE task TYPE task_status DEFAULT 'queued'; \
         DEFINE FIELD IF NOT EXISTS active_key ON TABLE task TYPE option<string>; \
         DEFINE FIELD IF NOT EXISTS lease_owner ON TABLE task TYPE option<string>; \
         DEFINE FIELD IF NOT EXISTS lease_epoch ON TABLE task TYPE int DEFAULT 0; \
         DEFINE FIELD IF NOT EXISTS lease_expires_at ON TABLE task TYPE option<datetime>; \
         DEFINE FIELD IF NOT EXISTS claims ON TABLE task TYPE int DEFAULT 0; \
         DEFINE FIELD IF NOT EXISTS recoveries ON TABLE task TYPE int DEFAULT 0; \
         DEFINE FIELD IF NOT EXISTS error ON TABLE task TYPE option<string>; \
         DEFINE FIELD IF NOT EXISTS requested_by ON TABLE task TYPE option<string>; \
         DEFINE FIELD IF NOT EXISTS created_at ON TABLE task TYPE datetime DEFAULT time::now(); \
         DEFINE FIELD IF NOT EXISTS updated_at ON TABLE task TYPE datetime DEFAULT time::now(); \
         DEFINE FIELD IF NOT EXISTS claimed_at ON TABLE task TYPE option<datetime>; \
         DEFINE FIELD IF NOT EXISTS finished_at ON TABLE task TYPE option<datetime>; \
         DEFINE INDEX IF NOT EXISTS task_status_kind ON TABLE task COLUMNS status, kind; \
         CREATE task:⟨11111111111111111111111111111111⟩ SET kind = 'memory_consolidate', status = 'running', \
             active_key = 'memory_consolidate:legacy', lease_owner = 'legacy', lease_epoch = 1; \
         CREATE task:⟨22222222222222222222222222222222⟩ SET kind = 'agent_run', status = 'completed', \
             finished_at = time::now();",
    )
    .await
    .expect("seed the pre-R6 task table");

    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema over the pre-R6 table");
    assert_eq!(
        ibis_db::migrate::migrate(exec.as_ref())
            .await
            .expect("migrate"),
        2
    );

    let store = DbTaskStore::new(exec.clone());
    let running = store
        .get("11111111111111111111111111111111")
        .await
        .expect("get running")
        .expect("row");
    assert_eq!(
        running.status, "running",
        "the status survived the migration"
    );
    assert_eq!(running.lease_owner.as_deref(), Some("legacy"));
    assert!(!running.cancel_requested, "the A5 flag backfilled to false");
    let done = store
        .get("22222222222222222222222222222222")
        .await
        .expect("get completed")
        .expect("row");
    assert_eq!(done.status, "completed");
    assert!(!done.cancel_requested);

    // The extended union accepts the new value on the migrated store, and the
    // re-created status index still answers range queries.
    assert!(store
        .finish(
            "11111111111111111111111111111111",
            "legacy",
            1,
            TaskStatus::Cancelled,
            Some("cancelled: migrated"),
            &TaskCheckpoint::default(),
        )
        .await
        .expect("finish cancelled on the migrated store"));
    let cancelled = store
        .get("11111111111111111111111111111111")
        .await
        .expect("get cancelled")
        .expect("row");
    assert_eq!(cancelled.status, "cancelled");
    assert_eq!(cancelled.display_status(), TaskDisplayStatus::Cancelled);
    assert!(store
        .claim("11111111111111111111111111111111", "owner-a", &policy())
        .await
        .expect("claim")
        .is_none());
    assert_eq!(store.prune(30).await.expect("prune"), 0);

    cleanup(&exec, &db_name).await;
}

/// A config with one enabled agent backend (the live drain builds the real
/// registry from it; the test injects a recording registry instead).
fn agent_config(vendor: ibis_agents::AgentVendor) -> ibis_core::config::Config {
    let mut cfg = ibis_core::config::Config::default();
    let mut backend = ibis_core::config::AgentBackendConfig::for_key(vendor.key());
    backend.enabled = true;
    backend.delegation = ibis_core::config::AgentDelegation {
        enabled: true,
        max_turns: 8,
        timeout_secs: 30,
    };
    cfg.ai
        .agent_backends
        .insert(vendor.key().to_string(), backend);
    cfg
}
