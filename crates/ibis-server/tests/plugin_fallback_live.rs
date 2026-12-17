//! WQ-12 T0.4 — plugin-only one-shot fallback on a live store.
//!
//! Proves the exit criteria: two plugin children never run two passes on one
//! store; an expired lease is taken over with a new fencing epoch; a
//! reachable daemon makes the child a no-op; the wall-clock budget cancels a
//! stuck pass and releases the lease; and one pass never exceeds the client
//! item budget (`max_items 5`).
//!
//! Live test: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root), one scratch database per test, removed at the end. With
//! `IBIS_LIVE_REQUIRED=1` an unreachable server FAILS instead of skipping.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use ibis_ai::types::{Candidate, Content, GenerationConfig, Part};
use ibis_ai::{AIProvider, AiError, Client};
use ibis_core::config::Config;
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::runtime::CONSOLIDATION_DUTY;
use ibis_db::value::SurrealValue;
use ibis_db::{lease, schema};
use ibis_optimization::tasks::PassCheckpoint;
use ibis_optimization::{ObservationPassReport, Optimizer};
use ibis_server::consolidation::{
    daemon_reachable, plugin_fallback_gate, resolve_plugin_fallback_gate, run_plugin_fallback,
    run_with_consolidation_lease, DaemonSource, PluginFallbackGate, PluginFallbackOutcome,
    PLUGIN_FALLBACK_MAX_ITEMS,
};
use ibis_server::state::AppState;
use ibis_server::{assembly, resources, sampling, tool_discovery};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_wq12";

async fn connect_scratch(prefix: &str) -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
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

/// Two plugin children on one store: the second child must not run a pass
/// while the first holds the WQ-10 `consolidation` duty lease.
#[tokio::test]
async fn two_children_never_run_two_passes() {
    let Some((exec, db_name)) = connect_scratch("wq12t04_two").await else {
        return;
    };
    lease::ensure_table(exec.as_ref())
        .await
        .expect("lease table");

    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let child_a = {
        let exec = exec.clone();
        let started = started.clone();
        let release = release.clone();
        tokio::spawn(async move {
            run_with_consolidation_lease(
                exec,
                "child-a",
                30,
                1,
                Duration::from_secs(30),
                |_lost| async move {
                    started.notify_one();
                    release.notified().await;
                    Ok(1usize)
                },
            )
            .await
        })
    };
    started.notified().await;

    let child_b = run_with_consolidation_lease(
        exec.clone(),
        "child-b",
        30,
        1,
        Duration::from_secs(5),
        |_lost| async move {
            panic!("child B must not run a pass while child A holds the lease");
        },
    )
    .await;
    assert_eq!(child_b, PluginFallbackOutcome::Held);

    release.notify_one();
    assert_eq!(
        child_a.await.expect("child A task"),
        PluginFallbackOutcome::Ran { items: 1 }
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}

/// A crashed child leaves a live lease behind; once it expires the next
/// child takes over with an incremented fencing epoch, and the stale owner
/// can no longer heartbeat or release it.
#[tokio::test]
async fn expired_lease_is_taken_over_with_a_new_epoch() {
    let Some((exec, db_name)) = connect_scratch("wq12t04_takeover").await else {
        return;
    };
    lease::ensure_table(exec.as_ref())
        .await
        .expect("lease table");

    let first = lease::acquire(exec.as_ref(), CONSOLIDATION_DUTY, "child-a", 30)
        .await
        .expect("first acquire")
        .expect("child-a owns the duty");

    // Simulate the crash: the row keeps its owner/epoch but expires.
    exec.execute("UPDATE runtime_lease:⟨consolidation⟩ SET expires_at = time::now() - 1s;")
        .await
        .expect("expire lease");

    let outcome = run_with_consolidation_lease(
        exec.clone(),
        "child-b",
        30,
        1,
        Duration::from_secs(10),
        |_lost| async move { Ok(1usize) },
    )
    .await;
    assert_eq!(outcome, PluginFallbackOutcome::Ran { items: 1 });

    let taken = lease::read(exec.as_ref(), CONSOLIDATION_DUTY)
        .await
        .expect("read lease")
        .expect("lease row");
    assert_eq!(taken.owner, "child-b");
    assert!(
        taken.epoch > first.epoch,
        "takeover increments the fencing epoch ({} -> {})",
        first.epoch,
        taken.epoch
    );
    assert!(
        !lease::heartbeat(
            exec.as_ref(),
            CONSOLIDATION_DUTY,
            "child-a",
            first.epoch,
            30
        )
        .await
        .expect("stale heartbeat"),
        "the stale owner cannot renew the taken-over lease"
    );
    assert!(
        !lease::release(exec.as_ref(), CONSOLIDATION_DUTY, "child-a", first.epoch)
            .await
            .expect("stale release"),
        "the stale owner cannot release the taken-over lease"
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}

/// A daemon answering on the configured loopback port keeps ownership: the
/// child gate is a no-op even when it has a database bound.
#[tokio::test]
async fn daemon_present_makes_the_child_a_noop() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind daemon probe");
    let port = listener.local_addr().expect("addr").port();

    let mut cfg = Config {
        runtime_mode: "plugin".into(),
        ..Config::default()
    };
    assert!(daemon_reachable(i64::from(port)).await);
    assert_eq!(
        plugin_fallback_gate(&cfg, true, true),
        PluginFallbackGate::DaemonReachable
    );

    drop(listener);
    assert!(!daemon_reachable(i64::from(port)).await);
    assert_eq!(
        plugin_fallback_gate(&cfg, false, true),
        PluginFallbackGate::Run
    );

    // A daemon runtime is never a plugin child, listener or not.
    cfg.runtime_mode = "personal".into();
    assert_eq!(
        plugin_fallback_gate(&cfg, false, true),
        PluginFallbackGate::NotPlugin
    );
}

/// WQ-12 F3 live gate: a daemon on a custom port is discovered through the
/// documented `IBIS_MCP_URL` attach variable, and the production
/// `run_plugin_fallback` returns `Skipped(DaemonReachable)` — no pass runs.
/// The state has no DB on purpose: if discovery failed, the gate would fall
/// through to `NoDatabase`, so `DaemonReachable` proves the custom endpoint
/// won before the DB check.
#[tokio::test]
async fn custom_port_daemon_is_detected_and_the_child_skips() {
    let _lock = attach_env_lock().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind custom-port daemon");
    let port = listener.local_addr().expect("addr").port();
    let cfg = Config {
        runtime_mode: "plugin".into(),
        // Deliberately not the daemon port: only IBIS_MCP_URL can find it.
        port: 1,
        ..Config::default()
    };
    let _env = AttachEnvGuard::set(&format!("http://127.0.0.1:{port}/mcp"));
    let state = minimal_state(cfg).await;

    let (gate, endpoint) = resolve_plugin_fallback_gate(&state.config(), true).await;
    assert_eq!(gate, PluginFallbackGate::DaemonReachable);
    assert_eq!(
        endpoint.map(|matched| (matched.source, matched.addr.port())),
        Some((DaemonSource::AttachUrl, port))
    );

    let outcome = run_plugin_fallback(&state, "ibis").await;
    assert_eq!(
        outcome,
        PluginFallbackOutcome::Skipped(PluginFallbackGate::DaemonReachable),
        "a discovered daemon keeps sole ownership; the child runs no pass"
    );
}

/// WQ-12 F3: a listener on `cfg.port` is still detected when the attach
/// variable is unset (today's behavior preserved).
#[tokio::test]
async fn configured_port_daemon_is_still_detected() {
    let _lock = attach_env_lock().await;
    let _env = AttachEnvGuard::unset();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind configured-port daemon");
    let port = listener.local_addr().expect("addr").port();
    let cfg = Config {
        runtime_mode: "plugin".into(),
        port: i64::from(port),
        ..Config::default()
    };
    let (gate, endpoint) = resolve_plugin_fallback_gate(&cfg, true).await;
    assert_eq!(gate, PluginFallbackGate::DaemonReachable);
    assert_eq!(
        endpoint.map(|matched| (matched.source, matched.addr.port())),
        Some((DaemonSource::ConfiguredPort, port))
    );
}

/// WQ-12 F3 safety property, live: a non-Ibis listener (a raw TCP socket that
/// never speaks HTTP) still makes the child skip. The skip is the *only*
/// effect: capture already succeeded, `run_plugin_fallback` returns before
/// taking a lease or running a pass, so a false positive can never block
/// capture, corrupt data or run two passes.
#[tokio::test]
async fn non_ibis_listener_only_skips_the_pass() {
    let _lock = attach_env_lock().await;
    let _env = AttachEnvGuard::unset();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind foreign listener");
    let port = listener.local_addr().expect("addr").port();
    let cfg = Config {
        runtime_mode: "plugin".into(),
        port: i64::from(port),
        ..Config::default()
    };
    let state = minimal_state(cfg).await;

    let outcome = run_plugin_fallback(&state, "ibis").await;
    assert_eq!(
        outcome,
        PluginFallbackOutcome::Skipped(PluginFallbackGate::DaemonReachable),
        "a foreign listener may only skip the child pass"
    );
}

/// The wall-clock budget cancels a stuck pass and releases the lease so the
/// next child is not blocked until TTL expiry.
#[tokio::test]
async fn timeout_cancels_the_pass_and_releases_the_lease() {
    let Some((exec, db_name)) = connect_scratch("wq12t04_timeout").await else {
        return;
    };
    lease::ensure_table(exec.as_ref())
        .await
        .expect("lease table");

    let started = Instant::now();
    let outcome = run_with_consolidation_lease(
        exec.clone(),
        "child-slow",
        30,
        1,
        Duration::from_millis(150),
        |_lost| async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(0usize)
        },
    )
    .await;
    assert_eq!(outcome, PluginFallbackOutcome::TimedOut);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the one-shot budget must be enforced (elapsed {:?})",
        started.elapsed()
    );

    let next = lease::acquire(exec.as_ref(), CONSOLIDATION_DUTY, "child-next", 30)
        .await
        .expect("next acquire")
        .expect("the timed-out lease was released");
    assert_eq!(next.owner, "child-next");

    drop_scratch(exec.as_ref(), &db_name).await;
}

/// WQ-12 T0.4 budget measurement: 8 observations in the backlog, one
/// client-surface pass processes exactly 5 (`PLUGIN_FALLBACK_MAX_ITEMS`).
#[tokio::test]
async fn bounded_pass_processes_at_most_five_observations() {
    let Some((exec, db_name)) = connect_scratch("wq12t04_bounded").await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    for i in 0..8 {
        exec.execute(&format!(
            "CREATE memory:obs{i} SET kind = 'observation', status = 'current', \
             content = 'Routine output {i}.', confidence = 0.5, owner = 'agent', \
             visibility = 'team', project = repo:ibis;"
        ))
        .await
        .expect("seed observation");
    }

    let ai = Arc::new(NoiseAi::default());
    let optimizer = Optimizer::new(
        Some(exec.clone()),
        Some(ai.clone() as Arc<dyn AIProvider>),
        None,
    );
    let checkpoint = CountingCheckpoint::default();

    optimizer
        .consolidate_one_shot("repo:⟨ibis⟩", 20, Some(&checkpoint))
        .await
        .expect("bounded one-shot");

    assert_eq!(checkpoint.items(), PLUGIN_FALLBACK_MAX_ITEMS);
    assert_eq!(ai.calls.load(Ordering::SeqCst), PLUGIN_FALLBACK_MAX_ITEMS);
    assert_eq!(count_status(exec.as_ref(), "stale").await, 5);
    assert_eq!(count_status(exec.as_ref(), "current").await, 3);

    drop_scratch(exec.as_ref(), &db_name).await;
}

/// WQ-12 T1.1 closure: `details.capture_priority=fast` rows are selected
/// before older `queued` rows, so a bounded pass drains the fast path first.
#[tokio::test]
async fn fast_priority_observations_are_processed_first() {
    let Some((exec, db_name)) = connect_scratch("wq12t11_priority").await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    exec.execute(
        "CREATE memory:obs_queued SET kind = 'observation', status = 'current', \
         content = 'QUEUED-MARKER routine output.', confidence = 0.5, owner = 'agent', \
         visibility = 'team', project = repo:ibis, details = { capture_priority: 'queued' }, \
         created_at = time::now() - 1h;",
    )
    .await
    .expect("seed queued observation");
    exec.execute(
        "CREATE memory:obs_fast SET kind = 'observation', status = 'current', \
         content = 'FAST-MARKER durable finding.', confidence = 0.5, owner = 'agent', \
         visibility = 'team', project = repo:ibis, details = { capture_priority: 'fast' }, \
         created_at = time::now();",
    )
    .await
    .expect("seed fast observation");

    let ai = Arc::new(RecordingAi::default());
    let optimizer = Optimizer::new(
        Some(exec.clone()),
        Some(ai.clone() as Arc<dyn AIProvider>),
        None,
    );
    optimizer
        .consolidate_one_shot("repo:⟨ibis⟩", 1, None)
        .await
        .expect("priority one-shot");

    let prompts = ai.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 1, "the bounded pass processes one item");
    assert!(
        prompts[0].contains("FAST-MARKER"),
        "the fast row must be selected first: {}",
        prompts[0]
    );
    assert!(
        !prompts[0].contains("QUEUED-MARKER"),
        "the older queued row must wait: {}",
        prompts[0]
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}

/// A deterministic provider that records every prompt so the selection order
/// can be asserted; it returns `noise` for every observation.
#[derive(Default)]
struct RecordingAi {
    prompts: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl AIProvider for RecordingAi {
    fn name(&self) -> &str {
        "wq12-t11-recording"
    }

    async fn is_functional(&self) -> bool {
        true
    }

    async fn embed_text(&self, _text: &str) -> Result<Vec<f32>, AiError> {
        Ok(vec![0.1; 8])
    }

    async fn generate_content(
        &self,
        contents: &[Content],
        _config: GenerationConfig,
    ) -> Result<Candidate, AiError> {
        let text = contents
            .iter()
            .flat_map(|content| content.parts.iter())
            .map(|part| part.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        self.prompts.lock().unwrap().push(text);
        Ok(Candidate {
            content: Content {
                role: "model".into(),
                parts: vec![Part {
                    text: r#"{"action":"noise"}"#.to_string(),
                }],
            },
            ..Default::default()
        })
    }
}

/// A deterministic provider: every observation is routine noise, so a pass
/// has no durable side effects beyond the bounded decay.
#[derive(Default)]
struct NoiseAi {
    calls: AtomicUsize,
}

#[async_trait]
impl AIProvider for NoiseAi {
    fn name(&self) -> &str {
        "wq12-t04-noise"
    }

    async fn is_functional(&self) -> bool {
        true
    }

    async fn embed_text(&self, _text: &str) -> Result<Vec<f32>, AiError> {
        Ok(vec![0.1; 8])
    }

    async fn generate_content(
        &self,
        _contents: &[Content],
        _config: GenerationConfig,
    ) -> Result<Candidate, AiError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Candidate {
            content: Content {
                role: "model".into(),
                parts: vec![Part {
                    text: r#"{"action":"noise"}"#.to_string(),
                }],
            },
            ..Default::default()
        })
    }
}

#[derive(Default)]
struct CountingCheckpoint {
    items: AtomicUsize,
}

impl CountingCheckpoint {
    fn items(&self) -> usize {
        self.items.load(Ordering::SeqCst)
    }
}

impl PassCheckpoint for CountingCheckpoint {
    fn should_continue(&self) -> bool {
        true
    }

    fn item_done(&self, _item_id: &str, _outcome: &str, _items_total: usize) {
        self.items.fetch_add(1, Ordering::SeqCst);
    }

    fn scope_done(&self, _report: &ObservationPassReport) {}

    fn remaining_summaries(&self) -> Option<usize> {
        None
    }
}

#[derive(Debug, SurrealValue)]
struct StatusRow {
    status: Option<String>,
}

async fn count_status(exec: &dyn Executor, status: &str) -> usize {
    let sql =
        format!("SELECT status FROM memory WHERE kind = 'observation' AND status = '{status}';");
    let outcome = exec.execute(&sql).await.expect("status query");
    outcome
        .rows::<StatusRow>(&sql)
        .expect("decode status rows")
        .len()
}

/// WQ-12 F3: the smallest real [`AppState`] for the discovery gate — no DB, no
/// AI providers, no background workers. That is enough to drive the
/// production `run_plugin_fallback` path: the daemon check happens before the
/// database check, so `DaemonReachable` is observable without SurrealDB.
async fn minimal_state(cfg: Config) -> Arc<AppState> {
    let cfg = Arc::new(cfg);
    let db: Option<Arc<dyn Executor>> = None;
    let ticket = assembly::assemble_ticketing(db.clone()).await.0;
    let repopr = assembly::assemble_repopr(&ticket.config().clone());
    Arc::new(AppState {
        cfg: Arc::new(RwLock::new((*cfg).clone())),
        db: Arc::new(RwLock::new(db)),
        search: Arc::new(RwLock::new(Arc::new(
            ibis_search::search::SearchService::new(None, None),
        ))),
        ai: Arc::new(RwLock::new(Arc::new(Client::new(None, None, None)))),
        ticket,
        repopr,
        sessions: Mutex::new(std::collections::HashMap::new()),
        repo_ids: Arc::new(RwLock::new(std::collections::HashMap::new())),
        ingestion: Arc::new(ibis_ingest_dynamic::queue::ProjectIngestionManager::new(
            cfg.clone(),
            None,
        )),
        active_repos: vec![],
        db_process: Mutex::new(None),
        resource_subs: resources::ResourceSubscriptions::default(),
        sampling: Arc::new(sampling::SamplingSessionRegistry::new()),
        tasks: Mutex::new(None),
        task_shutdown: tokio_util::sync::CancellationToken::new(),
        tool_discovery: tool_discovery::ToolDiscovery::new(false),
    })
}

/// Serializes the tests that mutate `IBIS_MCP_URL` in this test binary. A
/// tokio mutex keeps the guard across the test's awaits (a std mutex would
/// trip `clippy::await_holding_lock`).
async fn attach_env_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

/// Sets/restores `IBIS_MCP_URL` around a test (edition 2021 keeps `set_var`
/// safe; the lock above makes the mutation deterministic).
struct AttachEnvGuard {
    previous: Option<std::ffi::OsString>,
}

impl AttachEnvGuard {
    fn set(value: &str) -> Self {
        let previous = std::env::var_os("IBIS_MCP_URL");
        std::env::set_var("IBIS_MCP_URL", value);
        AttachEnvGuard { previous }
    }

    fn unset() -> Self {
        let previous = std::env::var_os("IBIS_MCP_URL");
        std::env::remove_var("IBIS_MCP_URL");
        AttachEnvGuard { previous }
    }
}

impl Drop for AttachEnvGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var("IBIS_MCP_URL", value),
            None => std::env::remove_var("IBIS_MCP_URL"),
        }
    }
}
