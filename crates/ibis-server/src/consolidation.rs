//! F4 §B.5 — the daemon-owned consolidation loop.
//!
//! The consolidation backlog is drained by the long-lived runtime, never by
//! client surfaces: the daemon (`ibis run` / `ibis serve --team`) discovers
//! the projects that still hold raw observations and runs one
//! [`ibis_optimization::Optimizer::consolidate_loop`] pass per project on a
//! fixed cadence. On by default since WQ-12 T0.1 (`ai.consolidation.enabled`;
//! `--consolidate` forces it on, `enabled=false` opts out); the weekly
//! `memory_consolidate` automation stays the explicit human trigger, and
//! client surfaces (stdio plugin/IDE-host children) never start the loop
//! (T3: one runtime owns consolidation, so duplicate-supersede disappears
//! with the single-runtime topology).
//!
//! WQ-12 T0.4 adds the **plugin-only fallback**: after a successful
//! `capture_session_delta` in a plugin child, and only when no daemon answers
//! on a discovered loopback endpoint, the child runs one bounded background
//! pass (`PLUGIN_FALLBACK_MAX_ITEMS`, 180 s budget) under the WQ-10
//! `consolidation` duty lease. A held lease (daemon or another child) means
//! no pass; a lost lease stops it at the next item boundary. The daemon stays
//! the single owner of the continuous loop.
//!
//! WQ-12 F3 widens discovery beyond `cfg.port`: the explicit `IBIS_MCP_URL`
//! attach endpoint is probed first, then `cfg.port`, then the documented
//! fallback ports (3030/3031, the same set the Settings probe uses). Only
//! loopback endpoints are dialled, every candidate is bounded by a 250 ms
//! dial and the whole discovery by a 500 ms deadline. The probe is a plain
//! TCP dial, not an HTTP handshake: a non-Ibis listener is a **safe false
//! positive** that only makes the child skip its one-shot pass — it can never
//! block capture, run a second pass or corrupt data.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tracing::Instrument as _;

use tokio_util::sync::CancellationToken;

use ibis_core::config::Config;
use ibis_db::executor::Executor;
use ibis_db::ids::record_id_to_plain;
use ibis_db::runtime::CONSOLIDATION_DUTY;
use ibis_db::{lease, runtime};
use ibis_optimization::tasks::PassCheckpoint;

use crate::state::AppState;
use crate::tasks::{CreateOutcome, NewTask};

/// Floor for `ai.consolidation.interval_secs`: a pass of LLM calls under a
/// 60s cadence would only burn rate limits.
const MIN_INTERVAL_SECS: u64 = 60;

/// Observations drained per project pass (the `memory_consolidate` tool
/// default, `DEFAULT_CONSOLIDATION_ITEMS`): the loop drains gradually,
/// never a bulk sweep.
const MAX_ITEMS_PER_PROJECT: usize = 20;

/// WQ-9 T4.1: medium rows scanned per invariance-promotion transaction.
const PROMOTION_BATCH: usize = 500;

/// WQ-9 T3.5: rows per decay-sweep transaction and the daily cadence.
///
/// Tuned 2026-11-24: 500 rows (20 transactions on the 10k gate) measured
/// 2.0248 s; 1000 halves the transaction overhead and keeps the same
/// per-row math. The test threshold stays <2 s.
const SWEEP_BATCH: usize = 1000;
const DECAY_SWEEP_INTERVAL_SECS: u64 = 86_400;

/// WQ-9 T3.5/T4.1: the maintenance loop wakes every minute and checks the
/// cadence markers in `system:maintenance`; a restart never re-runs a fresh
/// pass.
const PROMOTION_MAINTENANCE_TICK_SECS: u64 = 60;

/// WQ-12 T0.4: a plugin child distills at most this many observations in its
/// one-shot fallback (the spec's `max_items 5`), so a client surface can
/// never turn a session stop into a backlog sweep. Single source of truth:
/// the optimizer also clamps its one-shot entry point to this value.
pub const PLUGIN_FALLBACK_MAX_ITEMS: usize =
    ibis_optimization::memory_consolidate::MAX_ONE_SHOT_ITEMS;

/// WQ-12 T0.4: wall-clock budget for the background one-shot. A pass that
/// exceeds it is cancelled and its lease released; capture is never blocked.
pub const PLUGIN_FALLBACK_TIMEOUT_SECS: u64 = 180;

/// Loopback daemon probe budget (same order as the collision check's 200 ms
/// dial): a slow/absent listener must not delay the capture response.
const DAEMON_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// WQ-12 F3: global budget for the whole discovery walk. At most four unique
/// loopback candidates (attach URL, `cfg.port`, two fallbacks) are dialled
/// sequentially; loopback refusals are immediate, and a filtered port can
/// never push the walk past this deadline.
const DAEMON_DISCOVERY_BUDGET: Duration = Duration::from_millis(500);

/// WQ-12 F3: fixed fallback ports, probed only after `IBIS_MCP_URL` and
/// `cfg.port`. This is the documented personal-daemon pair the Settings probe
/// already uses (F-004: 3030 then 3031); the set stays small on purpose — the
/// gate must never turn a session stop into a port scan.
const FALLBACK_DAEMON_PORTS: [u16; 2] = [3030, 3031];

/// Env var the IDE host / VS Code extension use to attach to a shared daemon.
const ATTACH_URL_ENV: &str = "IBIS_MCP_URL";

/// Serializes this process's own fallback passes: the WQ-10 lease excludes
/// other peers, this lock keeps one child from racing itself on two captures.
static FALLBACK_RUN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// One stable owner per process: repeated fallbacks renew their own lease
/// (epoch-fenced) instead of looking like a new peer on every capture.
static FALLBACK_OWNER: OnceLock<String> = OnceLock::new();

/// Gate for the daemon-owned loop: opt-in, and only the long-lived HTTP
/// daemon runs it — stdio children (plugin/IDE-host spawn contract) and
/// plugin isolation never do.
pub fn enabled(cfg: &Config) -> bool {
    cfg.ai.consolidation.enabled && cfg.mode != "stdio" && !cfg.is_plugin()
}

/// Starts the loop when the gate passes; when an operator opted in but the
/// runtime cannot honor it, the reason is logged (the setting must never be
/// silently dead).
pub fn start(
    state: &Arc<AppState>,
    shutdown: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    let cfg = state.config();
    if !enabled(&cfg) {
        return None;
    }
    if state.db().is_none() {
        tracing::warn!(
            "Consolidation loop enabled but no database is connected — not started (degraded mode)"
        );
        return None;
    }
    let interval = Duration::from_secs(cfg.ai.consolidation.interval_secs.max(MIN_INTERVAL_SECS));
    tracing::info!(
        "Consolidation loop started (daemon-owned, interval {}s, up to {MAX_ITEMS_PER_PROJECT} observations per project pass)",
        interval.as_secs()
    );
    let state = state.clone();
    Some(tokio::spawn(async move {
        // First tick fires immediately: a daemon restart drains its backlog
        // right away. `Delay` keeps a slow pass from bursting catch-up ticks,
        // and the single-task select keeps passes strictly sequential.
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = ticker.tick() => run_pass(&state).await,
            }
        }
        tracing::info!("Consolidation loop stopped");
    }))
}

/// WQ-9 T3.5/T4.1 + P3 hot reload: starts the daemon-owned dynamics
/// maintenance loop.
///
/// The daily `decay_sweep` and the weekly invariance promotion share the
/// consolidation worker duty (exactly one daemon owns them). The loop is
/// started for every daemon that owns the duty, **independent of the current
/// `memory.dynamics` values**: [`run_dynamics_maintenance`] re-reads
/// `state.search().dynamics` on every tick, so an `off`/`shadow` → `enforce`
/// hot reload (config watcher, [`crate::state::config_watch`]) starts
/// decay/promotion without a restart, and a disabled runtime only pays a
/// cheap settings read per tick. Client surfaces (stdio/plugin) never run it.
///
/// The tick stays fixed ([`PROMOTION_MAINTENANCE_TICK_SECS`]); the per-pass
/// `maintenance_due` check uses the *current*
/// `promotion_criteria.slow_pass_interval_secs`, so a reloaded cadence takes
/// effect on the next tick with no ticker re-arm. The cadence markers live in
/// `system:maintenance`, so a restart does not re-run a pass that already
/// happened inside its interval.
pub fn start_dynamics_maintenance(
    state: &Arc<AppState>,
    shutdown: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    let cfg = state.config();
    if cfg.mode == "stdio" || cfg.is_plugin() {
        return None;
    }
    if state.db().is_none() {
        tracing::warn!("Dynamics maintenance loop needs a database; not started (degraded mode)");
        return None;
    }
    let dynamics = state.search().dynamics.clone();
    tracing::info!(
        "Dynamics maintenance loop started (mode={}, decay_sweep={}, promotion={}; no-ops while disabled)",
        dynamics.mode.as_str(),
        dynamics.decay_sweep,
        dynamics.promotion
    );
    let state = state.clone();
    Some(tokio::spawn(async move {
        let mut ticker =
            tokio::time::interval(Duration::from_secs(PROMOTION_MAINTENANCE_TICK_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = ticker.tick() => run_dynamics_maintenance(&state).await,
            }
        }
        tracing::info!("Dynamics maintenance loop stopped");
    }))
}

/// Reads `system:maintenance`'s two cadence markers; a missing row/field means
/// "never run".
async fn maintenance_state(
    db: &dyn Executor,
) -> (
    Option<ibis_db::value::Datetime>,
    Option<ibis_db::value::Datetime>,
) {
    let outcome = db
        .execute("SELECT decay_sweep_last_run_at, promotion_last_run_at FROM system:maintenance;")
        .await;
    let Ok(outcome) = outcome else {
        return (None, None);
    };
    let Some(rows) = ibis_search::rows::normalize_rows(&outcome) else {
        return (None, None);
    };
    let Some(row) = ibis_search::rows::object_rows(&rows).into_iter().next() else {
        return (None, None);
    };
    let datetime = |key: &str| match ibis_search::rows::field(row, key) {
        ibis_db::value::Value::Datetime(value) => Some(*value),
        _ => None,
    };
    (
        datetime("decay_sweep_last_run_at"),
        datetime("promotion_last_run_at"),
    )
}

fn maintenance_due(last: Option<ibis_db::value::Datetime>, interval_secs: u64) -> bool {
    match last {
        Some(last) => {
            let elapsed = chrono::Utc::now()
                .signed_duration_since(last.into_inner())
                .num_seconds();
            // A clock jump backwards must not suppress the pass forever.
            elapsed < 0 || elapsed as u64 >= interval_secs
        }
        None => true,
    }
}

async fn run_dynamics_maintenance(state: &Arc<AppState>) {
    // Re-read on every tick: the config watcher may have flipped the mode or a
    // subsystem switch since the loop started. Disabled = no DB work at all.
    let dynamics = state.search().dynamics.clone();
    if !dynamics.is_enforce() || (!dynamics.decay_sweep && !dynamics.promotion) {
        return;
    }
    let Some(db) = state.db() else {
        return;
    };
    let (decay_last, promotion_last) = maintenance_state(db.as_ref()).await;
    if dynamics.decay_sweep
        && maintenance_due(decay_last, DECAY_SWEEP_INTERVAL_SECS)
        && run_decay_sweep(state).await
    {
        if let Err(err) = mark_maintenance_state(db.as_ref(), "decay_sweep_last_run_at").await {
            tracing::warn!("Dynamics maintenance: decay marker failed: {err}");
        }
    }
    if dynamics.promotion
        && maintenance_due(
            promotion_last,
            dynamics.promotion_criteria.slow_pass_interval_secs,
        )
        && run_promotion_pass(state).await
    {
        if let Err(err) = mark_maintenance_state(db.as_ref(), "promotion_last_run_at").await {
            tracing::warn!("Dynamics maintenance: promotion marker failed: {err}");
        }
    }
}

async fn mark_maintenance_state(db: &dyn Executor, field: &str) -> Result<(), String> {
    let field = match field {
        "decay_sweep_last_run_at" => "decay_sweep_last_run_at",
        "promotion_last_run_at" => "promotion_last_run_at",
        _ => return Err(format!("unknown maintenance marker {field:?}")),
    };
    db.execute(&format!(
        "UPSERT system:maintenance SET {field} = time::now();"
    ))
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

async fn run_decay_sweep(state: &Arc<AppState>) -> bool {
    let Some(tasks) = state.tasks() else {
        match state.search().decay_sweep(SWEEP_BATCH).await {
            Ok(report) => {
                tracing::info!(
                    target: "decay_sweep",
                    memories = report.memories_scanned,
                    stale = report.stale_marked,
                    edges = report.edges_updated,
                    elapsed_ms = report.elapsed_ms,
                    "decay_sweep_completed (no task store)"
                );
                return true;
            }
            Err(err) => {
                tracing::warn!("Dynamics maintenance: decay sweep failed: {err}");
                return false;
            }
        }
    };
    match tasks
        .run_decay_sweep(state.search().as_ref(), SWEEP_BATCH)
        .await
    {
        Ok(crate::tasks::TaskRunOutcome::Completed { task_id }) => {
            tracing::info!(target: "decay_sweep", task = %task_id, "decay_sweep_completed");
            true
        }
        Ok(crate::tasks::TaskRunOutcome::Degraded { reason }) => {
            tracing::warn!("Dynamics maintenance: decay sweep ran without a lease: {reason}");
            true
        }
        Ok(crate::tasks::TaskRunOutcome::AlreadyRunning { task_id }) => {
            tracing::info!("Dynamics maintenance: decay sweep already running ({task_id})");
            false
        }
        Ok(crate::tasks::TaskRunOutcome::Requeued { task_id }) => {
            tracing::info!("Dynamics maintenance: decay sweep requeued ({task_id})");
            false
        }
        Ok(crate::tasks::TaskRunOutcome::LeaseLost { task_id, reason }) => {
            tracing::warn!("Dynamics maintenance: decay sweep lease lost ({task_id}): {reason}");
            false
        }
        Ok(crate::tasks::TaskRunOutcome::Failed { task_id, error }) => {
            tracing::warn!("Dynamics maintenance: decay sweep failed ({task_id}): {error}");
            false
        }
        Ok(crate::tasks::TaskRunOutcome::Cancelled { task_id }) => {
            tracing::info!("Dynamics maintenance: decay sweep cancelled ({task_id})");
            false
        }
        Err(err) => {
            tracing::warn!("Dynamics maintenance: decay sweep failed: {err}");
            false
        }
    }
}

async fn run_promotion_pass(state: &Arc<AppState>) -> bool {
    match state.search().promotion_pass(PROMOTION_BATCH).await {
        Ok(report) => {
            tracing::info!(
                target: "promotion_pass",
                scanned = report.scanned,
                promoted = report.promoted,
                pinned = report.pinned,
                tense = report.tense_tasks.len(),
                elapsed_ms = report.elapsed_ms,
                "promotion_pass_completed"
            );
            // WQ-13 C2: the tense cases are recorded abstentions. The pass
            // owns the tier write only on `Promote`; the task store owner
            // queues one `memory_reflect` decision task per envelope and
            // never promotes the row. A missing store or repo skips the
            // queue (the pass outcome is unchanged).
            if !report.tense_tasks.is_empty() {
                match state.tasks() {
                    Some(tasks) => {
                        for envelope in &report.tense_tasks {
                            let new_task = match NewTask::promotion_reflection(
                                &envelope.project,
                                &envelope.memory_id,
                                &envelope.reason,
                                &envelope.evidence,
                                "promotion_pass",
                            ) {
                                Ok(new_task) => new_task,
                                Err(error) => {
                                    tracing::warn!(
                                        target: "promotion_pass",
                                        memory = %envelope.memory_id,
                                        "promotion tense task skipped: {error}"
                                    );
                                    continue;
                                }
                            };
                            match tasks.enqueue(new_task).await {
                                Ok(CreateOutcome::Created(row))
                                | Ok(CreateOutcome::Existing(row)) => {
                                    tracing::info!(
                                        target: "promotion_pass",
                                        task = %record_id_to_plain(&row.id),
                                        subject = %envelope.subject,
                                        "promotion_tense_task_queued"
                                    );
                                }
                                Err(error) => tracing::warn!(
                                    target: "promotion_pass",
                                    memory = %envelope.memory_id,
                                    "promotion tense task enqueue failed: {error}"
                                ),
                            }
                        }
                    }
                    None => tracing::debug!(
                        target: "promotion_pass",
                        tense = report.tense_tasks.len(),
                        "promotion tense tasks not queued: no task store"
                    ),
                }
            }
            true
        }
        Err(err) => {
            tracing::warn!("Dynamics maintenance: promotion pass failed: {err}");
            false
        }
    }
}

/// WQ-13 C4: detects cross-scope claim conflicts and enqueues one recorded
/// abstention per conflict. Detection is read-only; the task store owns the
/// queue and the UNIQUE active key is the idempotency barrier.
async fn run_conflict_pass(state: &Arc<AppState>) -> bool {
    let Some(db) = state.db() else {
        return false;
    };
    let report = match ibis_search::memory::scope::detect_scope_conflicts(db.as_ref()).await {
        Ok(report) => report,
        Err(err) => {
            tracing::warn!("Conflict pass: detection failed: {err}");
            return false;
        }
    };
    if report.conflicts.is_empty() {
        return true;
    }
    let Some(tasks) = state.tasks() else {
        tracing::debug!(
            target: "conflict_detection",
            conflicts = report.conflicts.len(),
            "conflict tasks not queued: no task store"
        );
        return true;
    };
    let mut queued = 0usize;
    for conflict in &report.conflicts {
        let subject = conflict.subject();
        match crate::conflict::conflict_kept_both(db.as_ref(), &subject).await {
            Ok(true) => {
                tracing::debug!(
                    target: "conflict_detection",
                    scope = %conflict.scope,
                    key = %conflict.key,
                    "conflict task skipped: keep-both already recorded"
                );
                continue;
            }
            Ok(false) => {}
            Err(err) => tracing::warn!(
                target: "conflict_detection",
                subject = %subject,
                "conflict keep-both lookup failed: {err}"
            ),
        }
        let new = match NewTask::conflict_reflection(
            &conflict.scope,
            &conflict.key,
            &conflict.reason(),
            &conflict.evidence_json(),
            "conflict_detection",
        ) {
            Ok(new) => new,
            Err(err) => {
                tracing::warn!(
                    target: "conflict_detection",
                    scope = %conflict.scope,
                    key = %conflict.key,
                    "conflict task envelope rejected: {err}"
                );
                continue;
            }
        };
        match tasks.enqueue(new).await {
            Ok(CreateOutcome::Created(row)) => {
                queued += 1;
                tracing::info!(
                    target: "conflict_detection",
                    task = %record_id_to_plain(&row.id),
                    subject = %subject,
                    "conflict_task_queued"
                );
            }
            Ok(CreateOutcome::Existing(row)) => tracing::debug!(
                target: "conflict_detection",
                task = %record_id_to_plain(&row.id),
                subject = %subject,
                "conflict_task_already_queued"
            ),
            Err(err) => tracing::warn!(
                target: "conflict_detection",
                subject = %subject,
                "conflict task enqueue failed: {err}"
            ),
        }
    }
    tracing::info!(
        target: "conflict_detection",
        claims = report.claims_scanned,
        scopes = report.scopes_scanned,
        conflicts = report.conflicts.len(),
        queued,
        "conflict_detection"
    );
    true
}

/// Builds the optimizer used by both the daemon pass and the tool.
pub fn build_optimizer(state: &Arc<AppState>) -> ibis_optimization::Optimizer {
    let mut optimizer = ibis_optimization::Optimizer::new(
        state.db(),
        Some(Arc::new(crate::state::ClientAIAdapter(state.ai())) as Arc<dyn ibis_ai::AIProvider>),
        Some(state.search()),
    );
    optimizer.dup_similarity_min = state.config().ai.consolidation.dup_similarity_min;
    optimizer.schema_enforcement = ibis_search::memory::details::SchemaEnforcement::resolve(
        &state.config().memory.schema_enforcement,
    );
    optimizer.decide_shadow = state.config().ai.decide.shadow;
    optimizer.embedding_dimensions = state.config().ai.embedding.dimensions.max(1);
    optimizer.observations = ibis_search::memory::observations::ObservationSettings::from_config(
        &state.config().ai.observations,
    );
    optimizer
}

/// WQ-12 T0.4: why the plugin child did or did not run its one-shot fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginFallbackGate {
    /// Not a plugin child: the daemon (or a plain CLI surface) owns the loop.
    NotPlugin,
    /// `ai.consolidation.enabled=false`.
    Disabled,
    /// A listener answers on a discovered loopback daemon endpoint.
    DaemonReachable,
    /// The child has no database bound yet (empty IDE window).
    NoDatabase,
    /// The bounded one-shot may run.
    Run,
}

impl PluginFallbackGate {
    /// Stable log/evidence reason.
    pub fn reason(self) -> &'static str {
        match self {
            PluginFallbackGate::NotPlugin => "not a plugin child",
            PluginFallbackGate::Disabled => "ai.consolidation.enabled=false",
            PluginFallbackGate::DaemonReachable => "daemon reachable",
            PluginFallbackGate::NoDatabase => "database not bound",
            PluginFallbackGate::Run => "run",
        }
    }
}

/// WQ-12 T0.4: the plugin fallback outcome (logged; never returned to the
/// capture caller).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginFallbackOutcome {
    /// The gate said no.
    Skipped(PluginFallbackGate),
    /// The bounded pass ran and completed `items` items.
    Ran { items: usize },
    /// Another peer (daemon or plugin child) holds the consolidation duty.
    Held,
    /// This child already has a fallback pass in flight; the capture is
    /// picked up by that pass or the next one instead of queueing a sweep.
    AlreadyRunning,
    /// The pass observed its own lease lost and stopped at an item boundary.
    LeaseLost,
    /// The pass exceeded [`PLUGIN_FALLBACK_TIMEOUT_SECS`].
    TimedOut,
    /// Lease/DB/pass failure (fail-open; capture already succeeded).
    Failed(String),
}

/// WQ-12 T0.4: pure topology gate. The daemon is the single owner of the
/// continuous loop; the child only distills when it is a plugin surface, no
/// daemon answers on any discovered endpoint, and it has a database bound.
pub fn plugin_fallback_gate(
    cfg: &Config,
    daemon_reachable: bool,
    database_bound: bool,
) -> PluginFallbackGate {
    if !cfg.is_plugin() {
        return PluginFallbackGate::NotPlugin;
    }
    if !cfg.ai.consolidation.enabled {
        return PluginFallbackGate::Disabled;
    }
    if daemon_reachable {
        return PluginFallbackGate::DaemonReachable;
    }
    if !database_bound {
        return PluginFallbackGate::NoDatabase;
    }
    PluginFallbackGate::Run
}

/// WQ-12 F3: where a matched daemon endpoint came from. The order is
/// deliberate: an explicit attach URL beats the local config, which beats the
/// documented fallbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonSource {
    /// `IBIS_MCP_URL` (the documented attach env var).
    AttachUrl,
    /// `cfg.port`, the listener this runtime would bind/attach to.
    ConfiguredPort,
    /// One of [`FALLBACK_DAEMON_PORTS`].
    FallbackPort,
}

impl DaemonSource {
    /// Stable log/evidence label; never contains the URL or credentials.
    pub fn as_str(self) -> &'static str {
        match self {
            DaemonSource::AttachUrl => "IBIS_MCP_URL",
            DaemonSource::ConfiguredPort => "cfg.port",
            DaemonSource::FallbackPort => "fallback-port",
        }
    }
}

/// WQ-12 F3: a loopback endpoint that answered the daemon probe. It carries
/// only `host:port` (never the attach URL, so userinfo cannot leak into logs)
/// plus the source for evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonEndpoint {
    pub addr: SocketAddr,
    pub source: DaemonSource,
}

/// Why an `IBIS_MCP_URL` value cannot be probed. Empty is "unset-equivalent"
/// and silent; the other two are logged at debug level (reason only, never
/// the value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachUrlError {
    Empty,
    Invalid,
    NotLoopback,
}

impl AttachUrlError {
    fn reason(self) -> &'static str {
        match self {
            AttachUrlError::Empty => "empty",
            AttachUrlError::Invalid => "invalid",
            AttachUrlError::NotLoopback => "not loopback",
        }
    }
}

/// WQ-12 F3: parses the documented attach shapes into a loopback socket:
/// `http://127.0.0.1:3030/mcp`, `https://[::1]:4443/mcp`, `127.0.0.1:3030`
/// (scheme omitted), `localhost:3030`, default ports (80/443), and values with
/// userinfo, path, query or fragment. Only `http`/`https` and loopback hosts
/// (IP literals or `localhost`) are accepted: probing a remote attach URL
/// would add network latency and could disable the local pass for a daemon
/// that does not own the child's store, so remote endpoints are ignored.
fn parse_attach_url(raw: &str) -> Result<SocketAddr, AttachUrlError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(AttachUrlError::Empty);
    }
    let (scheme, rest) = match raw.find("://") {
        Some(idx) => (&raw[..idx], &raw[idx + 3..]),
        None => ("http", raw),
    };
    let default_port = match scheme.trim().to_ascii_lowercase().as_str() {
        "http" => 80,
        "https" => 443,
        _ => return Err(AttachUrlError::Invalid),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Drop userinfo before parsing; it is never kept or logged.
    let host_port = authority.rsplit('@').next().unwrap_or("");
    if host_port.is_empty() {
        return Err(AttachUrlError::Invalid);
    }
    let (host, port) = split_attach_host_port(host_port, default_port)?;
    let host = host.trim();
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return Err(AttachUrlError::Invalid);
    }
    let ip = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else {
        match host.parse::<IpAddr>() {
            Ok(ip) => ip,
            // Hostnames are deliberately never resolved: without a DNS lookup
            // in the capture path we cannot prove loopback, so they are
            // treated as remote and ignored.
            Err(_) => return Err(AttachUrlError::NotLoopback),
        }
    };
    if !ip.is_loopback() {
        return Err(AttachUrlError::NotLoopback);
    }
    Ok(SocketAddr::new(ip, port))
}

/// Splits `host[:port]` / `[v6][:port]` from an attach URL authority.
fn split_attach_host_port(
    host_port: &str,
    default_port: u16,
) -> Result<(String, u16), AttachUrlError> {
    if let Some(rest) = host_port.strip_prefix('[') {
        let end = rest.find(']').ok_or(AttachUrlError::Invalid)?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            default_port
        } else {
            let raw = after.strip_prefix(':').ok_or(AttachUrlError::Invalid)?;
            parse_attach_port(raw)?
        };
        return Ok((host.to_string(), port));
    }
    match host_port.rsplit_once(':') {
        Some((host, raw_port)) => {
            // A bare IPv6 literal without brackets is ambiguous: reject it
            // instead of silently reading its tail as a port.
            if host.contains(':') {
                return Err(AttachUrlError::Invalid);
            }
            Ok((host.to_string(), parse_attach_port(raw_port)?))
        }
        None => Ok((host_port.to_string(), default_port)),
    }
}

fn parse_attach_port(raw: &str) -> Result<u16, AttachUrlError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(AttachUrlError::Invalid);
    }
    match raw.parse::<u16>() {
        Ok(0) | Err(_) => Err(AttachUrlError::Invalid),
        Ok(port) => Ok(port),
    }
}

/// WQ-12 F3: candidate endpoints in probe order, deduplicated by `host:port`
/// (the first, stronger source keeps the label). Pure and env-free so the
/// ordering is unit-testable without touching process state.
fn daemon_candidates(cfg: &Config, attach_url: Option<&str>) -> Vec<DaemonEndpoint> {
    let mut candidates: Vec<DaemonEndpoint> = Vec::new();
    let mut push = |addr: SocketAddr, source: DaemonSource| {
        if !candidates.iter().any(|candidate| candidate.addr == addr) {
            candidates.push(DaemonEndpoint { addr, source });
        }
    };
    if let Some(raw) = attach_url {
        match parse_attach_url(raw) {
            Ok(addr) => push(addr, DaemonSource::AttachUrl),
            Err(AttachUrlError::Empty) => {}
            Err(err) => tracing::debug!(
                reason = err.reason(),
                "Daemon discovery: ignoring IBIS_MCP_URL"
            ),
        }
    }
    if let Some(addr) = loopback_addr(cfg.port) {
        push(addr, DaemonSource::ConfiguredPort);
    }
    for port in FALLBACK_DAEMON_PORTS {
        push(
            SocketAddr::from(([127, 0, 0, 1], port)),
            DaemonSource::FallbackPort,
        );
    }
    candidates
}

/// `127.0.0.1:<port>` for a valid `cfg.port`, `None` for 0/negative/overflow.
fn loopback_addr(port: i64) -> Option<SocketAddr> {
    if !(1..=u16::MAX as i64).contains(&port) {
        return None;
    }
    Some(SocketAddr::from(([127, 0, 0, 1], port as u16)))
}

/// One bounded TCP dial. A listener that accepts at the kernel level counts:
/// the probe intentionally does not require an HTTP handshake (see the module
/// docs for the false-positive safety argument).
async fn dial(addr: SocketAddr, budget: Duration) -> bool {
    matches!(
        tokio::time::timeout(budget, tokio::net::TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// WQ-12 T0.4: is a daemon answering on the loopback port this runtime would
/// attach to? Kept for callers/tests that probe one explicit port; the gate
/// itself uses [`daemon_endpoint`] so a custom port can be discovered too.
pub async fn daemon_reachable(port: i64) -> bool {
    match loopback_addr(port) {
        Some(addr) => dial(addr, DAEMON_PROBE_TIMEOUT).await,
        None => false,
    }
}

/// WQ-12 F3: first loopback endpoint that answers, in candidate order
/// (`IBIS_MCP_URL` → `cfg.port` → fallback ports), bounded per candidate and
/// globally. The matched source is logged at debug level with `host:port`
/// only. `attach_url` is passed explicitly so tests do not depend on process
/// env; production goes through [`daemon_endpoint`].
pub async fn daemon_endpoint_with(
    cfg: &Config,
    attach_url: Option<&str>,
) -> Option<DaemonEndpoint> {
    let deadline = tokio::time::Instant::now() + DAEMON_DISCOVERY_BUDGET;
    for candidate in daemon_candidates(cfg, attach_url) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        if dial(candidate.addr, remaining.min(DAEMON_PROBE_TIMEOUT)).await {
            tracing::debug!(
                source = candidate.source.as_str(),
                addr = %candidate.addr,
                "Daemon discovery: listener matched"
            );
            return Some(candidate);
        }
    }
    None
}

/// WQ-12 F3: [`daemon_endpoint_with`] using the process `IBIS_MCP_URL`.
pub async fn daemon_endpoint(cfg: &Config) -> Option<DaemonEndpoint> {
    let attach = std::env::var(ATTACH_URL_ENV).ok();
    daemon_endpoint_with(cfg, attach.as_deref()).await
}

/// WQ-12 F3: boolean form for callers that only need the decision.
pub async fn daemon_reachable_any(cfg: &Config) -> bool {
    daemon_endpoint(cfg).await.is_some()
}

/// WQ-12 F3: production gate = discovery + [`plugin_fallback_gate`]. Returns
/// the matched endpoint (if any) so the caller can log the source. Discovery
/// is skipped for surfaces that can never run the fallback (non-plugin or
/// consolidation disabled), so a CLI/daemon never pays for probes.
///
/// Public so the live tests can drive the exact discovery+gate path without
/// an `AppState`; `run_plugin_fallback` calls this same function.
pub async fn resolve_plugin_fallback_gate(
    cfg: &Config,
    database_bound: bool,
) -> (PluginFallbackGate, Option<DaemonEndpoint>) {
    let endpoint = if cfg.is_plugin() && cfg.ai.consolidation.enabled {
        daemon_endpoint(cfg).await
    } else {
        None
    };
    (
        plugin_fallback_gate(cfg, endpoint.is_some(), database_bound),
        endpoint,
    )
}

/// WQ-12 T0.4: schedules the one-shot after a successful `capture_session_delta`.
///
/// Cheap and non-blocking by construction: the gate is re-evaluated inside the
/// spawned task (so the capture response is never delayed by the daemon probe)
/// and every failure is logged, never propagated.
pub fn spawn_plugin_fallback(state: &Arc<AppState>, project: &str) {
    let cfg = state.config();
    if !cfg.is_plugin() || !cfg.ai.consolidation.enabled {
        return;
    }
    let project = project.trim().to_string();
    if project.is_empty() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        run_plugin_fallback(&state, &project).await;
    });
}

/// WQ-12 T0.4: one background bounded pass for a plugin child.
///
/// Reuses the WQ-10 `consolidation` duty lease (same name as the daemon, same
/// epoch fencing): a held lease means another peer owns consolidation, so the
/// child returns without a pass. The lease is always taken, independent of
/// `runtime.leases.enabled`, because the no-double-pass contract is
/// unconditional for this path; that flag only tunes the TTL/heartbeat of the
/// daemon topology. The heartbeat stops the pass at the next item boundary if
/// the lease is lost.
pub async fn run_plugin_fallback(state: &Arc<AppState>, project: &str) -> PluginFallbackOutcome {
    let Ok(_serialized) = FALLBACK_RUN_LOCK.try_lock() else {
        tracing::debug!(
            project = %project,
            "Plugin fallback: a pass is already running in this child; skipping"
        );
        return PluginFallbackOutcome::AlreadyRunning;
    };
    let cfg = state.config();
    let (gate, endpoint) = resolve_plugin_fallback_gate(&cfg, state.db().is_some()).await;
    if gate != PluginFallbackGate::Run {
        tracing::debug!(
            project = %project,
            reason = gate.reason(),
            daemon_source = endpoint.map(|matched| matched.source.as_str()),
            "Plugin fallback: skipped"
        );
        return PluginFallbackOutcome::Skipped(gate);
    }
    let Some(db) = state.db() else {
        return PluginFallbackOutcome::Skipped(PluginFallbackGate::NoDatabase);
    };
    let (lease_secs, heartbeat_secs, _warnings) = cfg.runtime.leases.resolve();
    let optimizer = build_optimizer(state);
    let span = crate::telemetry::active_memory_consolidate_span(project);
    let outcome = run_with_consolidation_lease(
        db,
        fallback_owner(),
        lease_secs,
        heartbeat_secs,
        Duration::from_secs(PLUGIN_FALLBACK_TIMEOUT_SECS),
        |lost| async move {
            let checkpoint = OneShotCheckpoint::new(lost);
            optimizer
                .consolidate_one_shot(project, PLUGIN_FALLBACK_MAX_ITEMS, Some(&checkpoint))
                .await
                .map(|()| checkpoint.items())
        },
    )
    .instrument(span.clone())
    .await;
    match &outcome {
        PluginFallbackOutcome::Ran { items } => {
            crate::telemetry::record_pass_stats(
                &span,
                &crate::telemetry::PassStats {
                    items: *items as u64,
                    ..Default::default()
                },
            );
            crate::telemetry::record_pass_outcome(&span, crate::telemetry::PassOutcome::Completed);
            tracing::info!(
                project = %project,
                items,
                "Plugin fallback: one-shot consolidation completed"
            );
            state.maybe_project_memory(project).await;
        }
        PluginFallbackOutcome::TimedOut => {
            crate::telemetry::record_pass_outcome(&span, crate::telemetry::PassOutcome::Failed);
            tracing::warn!(
                project = %project,
                timeout_secs = PLUGIN_FALLBACK_TIMEOUT_SECS,
                "Plugin fallback: one-shot consolidation timed out"
            );
        }
        PluginFallbackOutcome::Failed(err) => {
            crate::telemetry::record_pass_outcome(&span, crate::telemetry::PassOutcome::Failed);
            tracing::warn!(
                project = %project,
                "Plugin fallback: one-shot consolidation failed: {err}"
            );
        }
        PluginFallbackOutcome::LeaseLost => {
            crate::telemetry::record_pass_outcome(&span, crate::telemetry::PassOutcome::Failed);
            tracing::warn!(
                project = %project,
                "Plugin fallback: consolidation lease lost; pass stopped"
            );
        }
        PluginFallbackOutcome::Held => {
            tracing::info!(
                project = %project,
                "Plugin fallback: consolidation duty held by another peer; skipping"
            );
        }
        PluginFallbackOutcome::AlreadyRunning => {
            tracing::debug!(
                project = %project,
                "Plugin fallback: pass already running in this child"
            );
        }
        PluginFallbackOutcome::Skipped(_) => {}
    }
    outcome
}

/// WQ-12 T0.4: acquires the WQ-10 `consolidation` duty lease, runs `pass`
/// under a heartbeat + wall-clock budget, then releases the lease with its
/// epoch. Public so the two-client/takeover/timeout tests drive the exact
/// production path without an `AppState`.
pub async fn run_with_consolidation_lease<F, Fut>(
    db: Arc<dyn Executor>,
    owner: &str,
    lease_secs: u64,
    heartbeat_secs: u64,
    timeout: Duration,
    pass: F,
) -> PluginFallbackOutcome
where
    F: FnOnce(Arc<AtomicBool>) -> Fut,
    Fut: Future<Output = Result<usize, String>>,
{
    let owner = owner.trim();
    if owner.is_empty() {
        return PluginFallbackOutcome::Failed("empty lease owner".to_string());
    }
    if let Err(err) = lease::ensure_table(db.as_ref()).await {
        return PluginFallbackOutcome::Failed(format!("runtime_lease table: {err}"));
    }
    let acquired = match lease::acquire(db.as_ref(), CONSOLIDATION_DUTY, owner, lease_secs).await {
        Ok(Some(lease)) => lease,
        Ok(None) => return PluginFallbackOutcome::Held,
        Err(err) => return PluginFallbackOutcome::Failed(format!("lease acquire: {err}")),
    };
    let lost = Arc::new(AtomicBool::new(false));
    let guard = LeaseGuard::start(
        db.clone(),
        owner.to_string(),
        acquired.epoch,
        lease_secs,
        heartbeat_secs,
        lost.clone(),
    );
    let result = tokio::time::timeout(timeout, pass(lost.clone())).await;
    let lease_lost = lost.load(Ordering::SeqCst);
    guard.release().await;
    match result {
        Ok(Ok(_)) if lease_lost => PluginFallbackOutcome::LeaseLost,
        Ok(Ok(items)) => PluginFallbackOutcome::Ran { items },
        Ok(Err(_)) if lease_lost => PluginFallbackOutcome::LeaseLost,
        Ok(Err(err)) => PluginFallbackOutcome::Failed(err),
        Err(_) => PluginFallbackOutcome::TimedOut,
    }
}

/// WQ-12 T0.4: the pass observer — the pass stops at the next item boundary
/// when the heartbeat reports the lease lost.
struct OneShotCheckpoint {
    lost: Arc<AtomicBool>,
    items: AtomicUsize,
}

impl OneShotCheckpoint {
    fn new(lost: Arc<AtomicBool>) -> Self {
        OneShotCheckpoint {
            lost,
            items: AtomicUsize::new(0),
        }
    }

    fn items(&self) -> usize {
        self.items.load(Ordering::SeqCst)
    }
}

impl PassCheckpoint for OneShotCheckpoint {
    fn should_continue(&self) -> bool {
        !self.lost.load(Ordering::SeqCst)
    }

    fn item_done(&self, _item_id: &str, _outcome: &str, _items_total: usize) {
        self.items.fetch_add(1, Ordering::SeqCst);
    }

    fn scope_done(&self, _report: &ibis_optimization::ObservationPassReport) {}

    fn remaining_summaries(&self) -> Option<usize> {
        None
    }
}

/// WQ-12 T0.4: the one-shot lease heartbeat; zero rows = fenced/lost, so the
/// pass is told to stop and the lease is never renewed with a stale epoch.
struct LeaseGuard {
    db: Arc<dyn Executor>,
    owner: String,
    epoch: i64,
    token: CancellationToken,
    heartbeat: tokio::task::JoinHandle<()>,
}

impl LeaseGuard {
    fn start(
        db: Arc<dyn Executor>,
        owner: String,
        epoch: i64,
        lease_secs: u64,
        heartbeat_secs: u64,
        lost: Arc<AtomicBool>,
    ) -> Self {
        let token = CancellationToken::new();
        let heartbeat = tokio::spawn(lease_heartbeat_loop(
            db.clone(),
            owner.clone(),
            epoch,
            lease_secs,
            heartbeat_secs,
            lost,
            token.clone(),
        ));
        LeaseGuard {
            db,
            owner,
            epoch,
            token,
            heartbeat,
        }
    }

    async fn release(self) {
        self.token.cancel();
        if tokio::time::timeout(Duration::from_secs(2), self.heartbeat)
            .await
            .is_err()
        {
            tracing::debug!("Plugin fallback: lease heartbeat did not stop within 2s");
        }
        match lease::release(
            self.db.as_ref(),
            CONSOLIDATION_DUTY,
            &self.owner,
            self.epoch,
        )
        .await
        {
            Ok(true) => tracing::debug!(
                owner = %self.owner,
                epoch = self.epoch,
                "Plugin fallback: consolidation lease released"
            ),
            Ok(false) => tracing::debug!(
                owner = %self.owner,
                epoch = self.epoch,
                "Plugin fallback: consolidation lease was already lost at release"
            ),
            Err(err) => {
                tracing::warn!("Plugin fallback: consolidation lease release failed: {err}")
            }
        }
    }
}

async fn lease_heartbeat_loop(
    db: Arc<dyn Executor>,
    owner: String,
    epoch: i64,
    lease_secs: u64,
    heartbeat_secs: u64,
    lost: Arc<AtomicBool>,
    token: CancellationToken,
) {
    let mut ticker = tokio::time::interval(Duration::from_secs(heartbeat_secs.max(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = token.cancelled() => break,
            _ = ticker.tick() => {
                match lease::heartbeat(
                    db.as_ref(),
                    CONSOLIDATION_DUTY,
                    &owner,
                    epoch,
                    lease_secs,
                )
                .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        lost.store(true, Ordering::SeqCst);
                        tracing::warn!(
                            owner = %owner,
                            epoch,
                            "Plugin fallback: consolidation lease lost; stopping the pass"
                        );
                        break;
                    }
                    Err(err) => tracing::warn!(
                        "Plugin fallback: lease heartbeat failed (will retry): {err}"
                    ),
                }
            }
        }
    }
}

fn fallback_owner() -> &'static str {
    FALLBACK_OWNER.get_or_init(runtime::owner_id).as_str()
}

/// One pass: discover the projects that still hold `current` observations
/// and drain each one (store-driven, so team clients can capture for repos
/// the server config does not know).
async fn run_pass(state: &Arc<AppState>) {
    // WQ-13 C4: surface cross-scope claim conflicts before the observation
    // drain. The pass is read-only and cheap when there are no claims; the
    // task store owns the queue.
    run_conflict_pass(state).await;
    let optimizer = build_optimizer(state);
    let projects = match optimizer.pending_observation_projects().await {
        Ok(projects) => projects,
        Err(err) => {
            tracing::warn!("ConsolidationLoop: project discovery failed: {err}");
            return;
        }
    };
    // E16 §4.2: queued tasks run first (their params/checkpoint are the
    // resume source), then discovery adds new projects. A queued task for a
    // project with no backlog still runs and releases its `active_key`.
    let mut queue: Vec<String> = Vec::new();
    if let Some(tasks) = state.tasks() {
        match tasks.active().await {
            Ok(active) => {
                for row in active {
                    // WQ-8 S6: an `agent_run` task is driven by its own
                    // runner, never by the consolidation loop.
                    if row.kind != ibis_optimization::tasks::TASK_KIND_MEMORY_CONSOLIDATE {
                        continue;
                    }
                    if let Some(project) = row.project {
                        if !queue.contains(&project) {
                            queue.push(project);
                        }
                    }
                }
            }
            Err(err) => tracing::warn!("ConsolidationLoop: active task discovery failed: {err}"),
        }
    }
    for project in projects {
        if !queue.contains(&project) {
            queue.push(project);
        }
    }
    if queue.is_empty() {
        return;
    }
    tracing::info!("ConsolidationLoop: pass over {} project(s)", queue.len());
    for project in queue {
        let Some(tasks) = state.tasks() else {
            let span = crate::telemetry::active_memory_consolidate_span(&project);
            // F17: no task store → no `RunnerCheckpoint`; the stats-only
            // checkpoint still fills ibis.items/ibis.summaries/… on the span
            // with the pass semantics unchanged.
            let stats = crate::tasks::StatsCheckpoint::new();
            let result = optimizer
                .consolidate_loop(&project, MAX_ITEMS_PER_PROJECT, Some(&stats))
                .instrument(span.clone())
                .await;
            crate::telemetry::record_pass_stats(&span, &stats.snapshot());
            match result {
                Err(err) => {
                    crate::telemetry::record_pass_outcome(
                        &span,
                        crate::telemetry::PassOutcome::Failed,
                    );
                    tracing::warn!("ConsolidationLoop: pass for {project} failed: {err}");
                }
                Ok(()) => {
                    crate::telemetry::record_pass_outcome(
                        &span,
                        crate::telemetry::PassOutcome::Completed,
                    );
                    tracing::info!("ConsolidationLoop: pass for {project} completed");
                    state.maybe_project_memory(&project).await;
                }
            }
            continue;
        };
        let max_summaries = state
            .config()
            .ai
            .observations
            .max_llm_summaries_per_pass
            .max(1) as usize;
        match tasks
            .run_project(
                &optimizer,
                &project,
                MAX_ITEMS_PER_PROJECT,
                max_summaries,
                "ibis.consolidation_loop",
            )
            .await
        {
            Ok(crate::tasks::TaskRunOutcome::Completed { task_id }) => {
                tracing::info!("ConsolidationLoop: pass for {project} completed ({task_id})");
                // Same projection refresh as the memory_consolidate tool.
                state.maybe_project_memory(&project).await;
            }
            Ok(crate::tasks::TaskRunOutcome::Degraded { reason }) => {
                tracing::warn!(
                    "ConsolidationLoop: pass for {project} ran without a lease: {reason}"
                );
                state.maybe_project_memory(&project).await;
            }
            Ok(crate::tasks::TaskRunOutcome::AlreadyRunning { task_id }) => {
                tracing::info!("ConsolidationLoop: pass for {project} already running ({task_id})");
            }
            Ok(crate::tasks::TaskRunOutcome::Requeued { task_id }) => {
                tracing::info!("ConsolidationLoop: pass for {project} requeued ({task_id})");
            }
            Ok(crate::tasks::TaskRunOutcome::LeaseLost { task_id, reason }) => {
                tracing::warn!("ConsolidationLoop: lease lost for {project} ({task_id}): {reason}");
            }
            Ok(crate::tasks::TaskRunOutcome::Failed { task_id, error }) => {
                tracing::warn!("ConsolidationLoop: pass for {project} failed ({task_id}): {error}");
            }
            Ok(crate::tasks::TaskRunOutcome::Cancelled { task_id }) => {
                tracing::info!("ConsolidationLoop: pass for {project} cancelled ({task_id})");
            }
            Err(err) => tracing::warn!("ConsolidationLoop: pass for {project} failed: {err}"),
        }
    }
    // WQ-9 T2.5: drain the reflection queue after the observation backlog.
    // Each task is claimed by the E16 runner before the pass runs.
    run_reflections(state, &optimizer).await;
}

/// WQ-9 T2.5: executes queued `memory_reflect` tasks, highest cluster
/// momentum first (`ORDER BY momentum_acc DESC, created_at ASC`).
async fn run_reflections(state: &Arc<AppState>, optimizer: &ibis_optimization::Optimizer) {
    let dynamics = state.search().dynamics.clone();
    if !dynamics.is_active() || !dynamics.is_enforce() {
        return;
    }
    let Some(tasks) = state.tasks() else {
        return;
    };
    // WQ-9 T3.3: a reflection task can be queued before the 2 s buffer flush;
    // drain the buffer first so the cluster row the task names exists.
    if let Some(db) = state.db() {
        let dim = state.config().ai.embedding.dimensions.max(1);
        if let Err(err) = state.search().buffer.flush(db.as_ref(), dim).await {
            tracing::warn!(
                "ConsolidationLoop: dynamics buffer flush before reflections failed: {err}"
            );
        }
    }
    let queued = match tasks.active_reflections().await {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!("ConsolidationLoop: reflection queue discovery failed: {err}");
            return;
        }
    };
    if queued.is_empty() {
        return;
    }
    tracing::info!(
        "ConsolidationLoop: {} reflection task(s) queued",
        queued.len()
    );
    for row in queued {
        let Some(project) = row.project.as_deref() else {
            continue;
        };
        let Some(params) = row.params.as_ref() else {
            continue;
        };
        let Some(cluster_id) = params.cluster_id.as_deref() else {
            // WQ-13 B5: identity continuation tasks are `memory_reflect` with
            // `cluster_id = None`; `active_reflections` already excludes them
            // (they stay queued for `ibis identity resolve`). This guard is the
            // defensive second barrier: the cluster pass never consumes them.
            continue;
        };
        match tasks
            .run_reflection(
                optimizer,
                project,
                cluster_id,
                params.invariant_id.as_deref(),
                params.momentum_acc,
            )
            .await
        {
            Ok(crate::tasks::TaskRunOutcome::Completed { task_id }) => tracing::info!(
                target: "memory_reflect",
                cluster = %cluster_id,
                task = %task_id,
                "memory_reflect_completed"
            ),
            Ok(crate::tasks::TaskRunOutcome::AlreadyRunning { task_id }) => {
                tracing::info!("ConsolidationLoop: reflection {task_id} already running")
            }
            Ok(crate::tasks::TaskRunOutcome::Requeued { task_id }) => {
                tracing::info!("ConsolidationLoop: reflection {task_id} requeued")
            }
            Ok(crate::tasks::TaskRunOutcome::LeaseLost { task_id, reason }) => {
                tracing::warn!("ConsolidationLoop: reflection lease lost ({task_id}): {reason}")
            }
            Ok(crate::tasks::TaskRunOutcome::Failed { task_id, error }) => {
                tracing::warn!("ConsolidationLoop: reflection failed ({task_id}): {error}")
            }
            Ok(crate::tasks::TaskRunOutcome::Cancelled { task_id }) => {
                tracing::info!("ConsolidationLoop: reflection cancelled ({task_id})")
            }
            Ok(crate::tasks::TaskRunOutcome::Degraded { reason }) => {
                tracing::warn!("ConsolidationLoop: reflection ran without a lease: {reason}")
            }
            Err(err) => tracing::warn!(
                "ConsolidationLoop: reflection for cluster {cluster_id} failed: {err}"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WQ-12 T0.1: the daemon-owned loop is on by default; an explicit
    /// `ai.consolidation.enabled=false` still opts out (F4 §B.5 rollback).
    #[test]
    fn default_config_runs_the_loop_and_false_opts_out() {
        assert!(enabled(&Config::default()));
        let mut cfg = Config::default();
        cfg.ai.consolidation.enabled = false;
        assert!(!enabled(&cfg));
    }

    /// Opt-in via config engages the loop on the daemon — personal and
    /// server runtime modes alike (both are long-lived daemons).
    #[test]
    fn enabled_config_runs_on_the_daemon() {
        let mut cfg = Config::default();
        cfg.ai.consolidation.enabled = true;
        assert!(enabled(&cfg));
        cfg.runtime_mode = "personal".into();
        assert!(enabled(&cfg));
        cfg.runtime_mode = "server".into();
        assert!(enabled(&cfg));
    }

    /// stdio children (the IDE-host/plugin spawn contract) are client
    /// surfaces: they never consolidate, T3.
    #[test]
    fn stdio_surfaces_never_run_the_loop() {
        let mut cfg = Config::default();
        cfg.ai.consolidation.enabled = true;
        cfg.mode = "stdio".into();
        assert!(!enabled(&cfg), "stdio is a client surface");
    }

    /// Plugin isolation is a client surface too, whatever the config says.
    #[test]
    fn plugin_isolation_never_runs_the_loop() {
        let mut cfg = Config::default();
        cfg.ai.consolidation.enabled = true;
        cfg.runtime_mode = "plugin".into();
        assert!(!enabled(&cfg));
    }

    /// WQ-9 T3.5/T4.1: the cadence marker suppresses a fresh pass, and a
    /// backwards clock jump cannot suppress it forever.
    #[test]
    fn maintenance_due_respects_the_marker() {
        let now = chrono::Utc::now();
        let at = |delta_days: i64| {
            Some(ibis_db::value::Datetime::from(
                now + chrono::Duration::days(delta_days),
            ))
        };
        assert!(maintenance_due(None, 604_800));
        assert!(!maintenance_due(at(-1), 604_800));
        assert!(maintenance_due(at(-8), 604_800));
        assert!(maintenance_due(at(1), 604_800), "future marker is due");
        assert!(maintenance_due(at(-1), 0), "zero interval is always due");
        assert!(!maintenance_due(at(0), DECAY_SWEEP_INTERVAL_SECS));
        assert!(maintenance_due(at(-2), DECAY_SWEEP_INTERVAL_SECS));
    }

    /// WQ-12 T0.4: the plugin child only runs the one-shot when it is a
    /// plugin surface, consolidation is on, no daemon answers and the DB is
    /// bound. A reachable daemon always wins (the daemon remains the single
    /// owner of the continuous loop).
    #[test]
    fn plugin_fallback_gate_matrix() {
        let mut cfg = Config {
            runtime_mode: "plugin".into(),
            ..Config::default()
        };
        assert_eq!(
            plugin_fallback_gate(&cfg, false, true),
            PluginFallbackGate::Run
        );
        assert_eq!(
            plugin_fallback_gate(&cfg, true, true),
            PluginFallbackGate::DaemonReachable
        );
        assert_eq!(
            plugin_fallback_gate(&cfg, false, false),
            PluginFallbackGate::NoDatabase
        );

        cfg.ai.consolidation.enabled = false;
        assert_eq!(
            plugin_fallback_gate(&cfg, false, true),
            PluginFallbackGate::Disabled
        );

        // A daemon (personal/server) is not a plugin child even when no
        // listener answers yet: it must not take the fallback path.
        let mut daemon = Config::default();
        daemon.ai.consolidation.enabled = true;
        assert_eq!(
            plugin_fallback_gate(&daemon, false, true),
            PluginFallbackGate::NotPlugin
        );
        daemon.runtime_mode = "server".into();
        assert_eq!(
            plugin_fallback_gate(&daemon, false, true),
            PluginFallbackGate::NotPlugin
        );
    }

    /// The daemon probe is a plain loopback dial with a short budget.
    #[tokio::test]
    async fn daemon_reachable_probes_the_loopback_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        assert!(daemon_reachable(i64::from(port)).await);
        drop(listener);
        assert!(!daemon_reachable(i64::from(port)).await);
        assert!(!daemon_reachable(0).await);
        assert!(!daemon_reachable(-1).await);
        assert!(!daemon_reachable(i64::from(u16::MAX) + 1).await);
    }

    /// WQ-12 F3: every documented `IBIS_MCP_URL` shape resolves to a loopback
    /// socket; userinfo/path/query are dropped and default ports apply.
    #[test]
    fn attach_url_parser_accepts_documented_shapes() {
        let cases = [
            ("http://127.0.0.1:4040/mcp", ("127.0.0.1", 4040)),
            ("https://127.0.0.1:4443/mcp", ("127.0.0.1", 4443)),
            ("http://[::1]:4050/mcp", ("::1", 4050)),
            ("http://[::1]/mcp", ("::1", 80)),
            ("127.0.0.1:4040/mcp", ("127.0.0.1", 4040)),
            ("localhost:4040", ("127.0.0.1", 4040)),
            ("HTTP://LOCALHOST:4040/mcp", ("127.0.0.1", 4040)),
            ("http://user:secret@127.0.0.1:4040/mcp", ("127.0.0.1", 4040)),
            ("http://127.0.0.1", ("127.0.0.1", 80)),
            ("https://127.0.0.1/mcp", ("127.0.0.1", 443)),
            (" http://127.0.0.1:4040/mcp?x=1#frag ", ("127.0.0.1", 4040)),
        ];
        for (raw, (host, port)) in cases {
            let addr = parse_attach_url(raw).unwrap_or_else(|err| {
                panic!("{raw:?} must parse, got {err:?}");
            });
            assert_eq!(addr.port(), port, "{raw:?}");
            assert_eq!(addr.ip().to_string(), host, "{raw:?}");
            assert!(addr.ip().is_loopback(), "{raw:?}");
        }
    }

    /// WQ-12 F3: empty, malformed, unsupported-scheme and remote values are
    /// rejected (never panic); the caller logs the reason and keeps probing.
    #[test]
    fn attach_url_parser_rejects_invalid_and_remote() {
        for raw in [
            "not a url",
            "http://",
            "http://:4040/mcp",
            "http://127.0.0.1:0/mcp",
            "http://127.0.0.1:70000/mcp",
            "http://127.0.0.1:abc/mcp",
            "http://[::1:4040/mcp",
            "ws://127.0.0.1:4040/mcp",
            "::1",
        ] {
            assert_eq!(
                parse_attach_url(raw),
                Err(AttachUrlError::Invalid),
                "{raw:?}"
            );
        }
        assert_eq!(parse_attach_url(""), Err(AttachUrlError::Empty));
        assert_eq!(parse_attach_url("  "), Err(AttachUrlError::Empty));
        for raw in [
            "http://10.0.0.5:3030/mcp",
            "https://team.example.com/mcp",
            "http://[2001:db8::1]:3030/mcp",
        ] {
            assert_eq!(
                parse_attach_url(raw),
                Err(AttachUrlError::NotLoopback),
                "{raw:?}"
            );
        }
    }

    /// WQ-12 F3: candidate order is attach URL → `cfg.port` → the fixed
    /// fallbacks, deduplicated by address, and never wider than that set.
    #[test]
    fn daemon_candidates_are_ordered_deduplicated_and_bounded() {
        let mut cfg = Config {
            port: 4040,
            ..Config::default()
        };
        let candidates = daemon_candidates(&cfg, Some("http://127.0.0.1:5050/mcp"));
        let seen: Vec<(DaemonSource, u16)> = candidates
            .iter()
            .map(|candidate| (candidate.source, candidate.addr.port()))
            .collect();
        assert_eq!(
            seen,
            vec![
                (DaemonSource::AttachUrl, 5050),
                (DaemonSource::ConfiguredPort, 4040),
                (DaemonSource::FallbackPort, 3030),
                (DaemonSource::FallbackPort, 3031),
            ]
        );
        assert!(candidates
            .iter()
            .all(|candidate| candidate.addr.ip().is_loopback()));

        // The default config port already is 3030: no duplicate fallback.
        cfg.port = 3030;
        let candidates = daemon_candidates(&cfg, None);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| (candidate.source, candidate.addr.port()))
                .collect::<Vec<_>>(),
            vec![
                (DaemonSource::ConfiguredPort, 3030),
                (DaemonSource::FallbackPort, 3031),
            ]
        );

        // Invalid/empty attach values and an invalid cfg.port leave only the
        // fixed fallbacks; the total stays bounded.
        cfg.port = 0;
        for attach in [
            None,
            Some(""),
            Some("not a url"),
            Some("http://10.0.0.5/mcp"),
        ] {
            let candidates = daemon_candidates(&cfg, attach);
            assert_eq!(candidates.len(), 2, "{attach:?}");
            assert!(candidates
                .iter()
                .all(|candidate| candidate.source == DaemonSource::FallbackPort));
        }
    }

    /// WQ-12 F3: the explicit attach URL is probed first, so a daemon on a
    /// custom port is detected even when `cfg.port` points elsewhere.
    #[tokio::test]
    async fn discovery_prefers_the_attach_url() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let cfg = Config {
            port: 1,
            ..Config::default()
        };
        let endpoint = daemon_endpoint_with(&cfg, Some(&format!("http://127.0.0.1:{port}/mcp")))
            .await
            .expect("custom-port daemon detected");
        assert_eq!(endpoint.source, DaemonSource::AttachUrl);
        assert_eq!(endpoint.addr.port(), port);
    }

    /// WQ-12 F3: a listener on `cfg.port` is still detected (today's
    /// behavior) when the attach URL does not answer.
    #[tokio::test]
    async fn discovery_falls_back_to_the_configured_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let closed = closed_loopback_port();
        let cfg = Config {
            port: i64::from(port),
            ..Config::default()
        };
        let endpoint = daemon_endpoint_with(&cfg, Some(&format!("http://127.0.0.1:{closed}/mcp")))
            .await
            .expect("configured port detected");
        assert_eq!(endpoint.source, DaemonSource::ConfiguredPort);
        assert_eq!(endpoint.addr.port(), port);
    }

    /// WQ-12 F3: the process seam (`IBIS_MCP_URL`) drives production
    /// discovery. The env var is process-global, so the test serializes it
    /// and restores the previous value on drop.
    #[tokio::test]
    async fn discovery_honors_the_process_attach_env() {
        let _lock = attach_env_lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let _env = AttachEnvGuard::set(&format!("http://127.0.0.1:{port}/mcp"));
        let cfg = Config {
            port: 1,
            ..Config::default()
        };
        let endpoint = daemon_endpoint(&cfg).await.expect("env daemon detected");
        assert_eq!(endpoint.source, DaemonSource::AttachUrl);
        assert_eq!(endpoint.addr.port(), port);
    }

    /// WQ-12 F3 safety property: a listener that is not Ibis (it never speaks
    /// HTTP) still counts as "daemon reachable" — the gate skips the child's
    /// pass. That false positive is safe: capture already succeeded, no pass
    /// runs, and nothing is written twice.
    #[tokio::test]
    async fn non_ibis_listener_only_skips_the_pass() {
        let _lock = attach_env_lock().await;
        let _env = AttachEnvGuard::unset();
        // Bound but never accepted: the TCP backlog answers the dial exactly
        // like a foreign local service would.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let cfg = Config {
            runtime_mode: "plugin".into(),
            port: i64::from(port),
            ..Config::default()
        };
        let (gate, endpoint) = resolve_plugin_fallback_gate(&cfg, true).await;
        assert_eq!(gate, PluginFallbackGate::DaemonReachable);
        assert_eq!(gate.reason(), "daemon reachable");
        assert_eq!(
            endpoint.map(|matched| matched.source),
            Some(DaemonSource::ConfiguredPort)
        );
        assert_ne!(gate, PluginFallbackGate::Run);
    }

    /// Bind an ephemeral port and release it: the dial is refused immediately,
    /// which is the "no daemon there" shape the ordering tests need.
    fn closed_loopback_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        port
    }

    /// Serializes the tests that mutate `IBIS_MCP_URL`. A tokio mutex keeps
    /// the guard across the test's awaits (a std mutex would trip
    /// `clippy::await_holding_lock`).
    async fn attach_env_lock() -> tokio::sync::MutexGuard<'static, ()> {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        LOCK.lock().await
    }

    /// Sets/restores `IBIS_MCP_URL` around a test (edition 2021 keeps
    /// `set_var` safe; the lock above makes the mutation deterministic).
    struct AttachEnvGuard {
        previous: Option<std::ffi::OsString>,
    }

    impl AttachEnvGuard {
        fn set(value: &str) -> Self {
            let previous = std::env::var_os(ATTACH_URL_ENV);
            std::env::set_var(ATTACH_URL_ENV, value);
            AttachEnvGuard { previous }
        }

        fn unset() -> Self {
            let previous = std::env::var_os(ATTACH_URL_ENV);
            std::env::remove_var(ATTACH_URL_ENV);
            AttachEnvGuard { previous }
        }
    }

    impl Drop for AttachEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(ATTACH_URL_ENV, value),
                None => std::env::remove_var(ATTACH_URL_ENV),
            }
        }
    }

    #[test]
    fn fallback_owner_is_stable_within_the_process() {
        assert_eq!(fallback_owner(), fallback_owner());
        assert!(!fallback_owner().is_empty());
    }
}
