//! WQ-10 T2.2 — role/duty gating for the background workers and the first
//! production caller of [`ibis_db::runtime::ensure_table`].
//!
//! The plan resolves `runtime.role` + `runtime.worker.duties` +
//! `runtime.auto.*` once per boot. With `runtime.leases.enabled=false` (the
//! default) every worker starts exactly as before: the plan only filters by
//! role/duties, which are `all` + the six built-ins by default.
//!
//! With leases on, the runtime registers its peer row, acquires one
//! [`ibis_db::lease`] per enabled duty and hands each worker a token that is
//! cancelled when the lease is lost. A duty held by another peer is **not**
//! started (no duplicate notification pass, polling loop, batch embedder,
//! indexer or consolidation loop). On shutdown the leases are released with
//! their epoch and the peer row is removed.
//!
//! # `role=auto`
//!
//! Opt-in negotiation: `auto.capabilities` must contain `worker` (or `ingest`
//! for the log watcher); with `auto.allow_heavy=false` the heavy duties
//! (`consolidation`, `batch`, `indexing`) are not taken. Affinity scoping for
//! `indexing` is declared, not enforced here (it needs the repo identity of
//! WQ-10 T2.3).
//!
//! # Deliberately not here
//!
//! - The log watcher's per-source `log_ingest:<source>` lease is WQ-11 T4.1;
//!   T2.2 gates it by role only (the source set is a WQ-11 concern).
//! - MCP surface gating (`role=mcp` still serves the surface in v1; only the
//!   background duties are gated).
//! - `GET /api/v1/runtime/status` is T2.4.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ibis_core::config::{Config, RuntimeRole};
use ibis_db::executor::Executor;
use ibis_db::runtime::{self, RuntimeRegistration, BATCH_DUTY, CONSOLIDATION_DUTY, INDEXING_DUTY};
use ibis_db::{lease, value::Datetime};
use tokio_util::sync::CancellationToken;

/// Duties that are CPU/GPU/LLM heavy for `role=auto` with `allow_heavy=false`.
pub const HEAVY_DUTIES: [&str; 3] = [CONSOLIDATION_DUTY, BATCH_DUTY, INDEXING_DUTY];

/// The resolved boot topology.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopologyPlan {
    pub role: RuntimeRole,
    pub duties: Vec<String>,
    pub capabilities: Vec<String>,
    pub allow_heavy: bool,
    pub leases_enabled: bool,
    pub schema_owner: bool,
    pub lease_secs: u64,
    pub heartbeat_secs: u64,
    /// `host:pid:uuid8` — shared with the lease and the peer row.
    pub owner: String,
    pub warnings: Vec<String>,
}

impl TopologyPlan {
    /// Resolves the config once; every clamp/unknown value is a warning, never
    /// a boot failure.
    pub fn resolve(cfg: &Config) -> Self {
        Self::resolve_with_owner(cfg, None)
    }

    /// Test/override owner id. Production leaves `None` so the process-wide
    /// [`runtime::owner_id`] is used; a live test that runs two runtimes in one
    /// process injects two distinct ids (the owner id is intentionally one
    /// value per process, shared by the peer row and every lease).
    pub fn resolve_with_owner(cfg: &Config, owner: Option<String>) -> Self {
        let (role, mut warnings) = cfg.runtime.resolve_role();
        let (duties, duty_warnings) = cfg.runtime.worker.resolve_duties();
        let (capabilities, capability_warnings) = cfg.runtime.auto.resolve_capabilities();
        let (lease_secs, heartbeat_secs, lease_warnings) = cfg.runtime.leases.resolve();
        warnings.extend(duty_warnings);
        warnings.extend(capability_warnings);
        warnings.extend(lease_warnings);
        TopologyPlan {
            role,
            duties,
            capabilities,
            allow_heavy: cfg.runtime.auto.allow_heavy,
            leases_enabled: cfg.runtime.leases.enabled,
            schema_owner: cfg.runtime.leases.schema_owner,
            lease_secs,
            heartbeat_secs,
            owner: owner.unwrap_or_else(runtime::owner_id),
            warnings,
        }
    }

    fn role_allows_worker(&self) -> bool {
        match self.role {
            RuntimeRole::All | RuntimeRole::Worker => true,
            RuntimeRole::Auto => self.capabilities.iter().any(|name| name == "worker"),
            RuntimeRole::Mcp | RuntimeRole::Ingest => false,
        }
    }

    /// `true` when this process may run the log watcher (role `ingest`/`all`,
    /// or `auto` advertising `ingest`).
    pub fn runs_ingest(&self) -> bool {
        match self.role {
            RuntimeRole::All | RuntimeRole::Ingest => true,
            RuntimeRole::Auto => self.capabilities.iter().any(|name| name == "ingest"),
            RuntimeRole::Mcp | RuntimeRole::Worker => false,
        }
    }

    /// `true` when the role and the duty list allow `duty`.
    pub fn runs_worker_duty(&self, duty: &str) -> bool {
        if !self.role_allows_worker() || !self.duties.iter().any(|name| name == duty) {
            return false;
        }
        if self.role == RuntimeRole::Auto && !self.allow_heavy && HEAVY_DUTIES.contains(&duty) {
            return false;
        }
        true
    }

    /// The enabled duties in config order.
    pub fn worker_duties(&self) -> Vec<String> {
        self.duties
            .iter()
            .filter(|duty| self.runs_worker_duty(duty))
            .cloned()
            .collect()
    }

    /// The `[TOPOLOGY]` boot line.
    pub fn summary(&self) -> String {
        format!(
            "role={} duties=[{}] leases={} owner={}",
            self.role.as_str(),
            self.worker_duties().join(","),
            self.leases_enabled,
            self.owner
        )
    }
}

/// One acquired duty and its heartbeat.
struct DutyLease {
    epoch: i64,
    token: CancellationToken,
    heartbeat: tokio::task::JoinHandle<()>,
}

/// The live topology: the resolved plan plus the acquired duties and the peer
/// registration. Always cheap to share; with leases off it is a plain plan.
pub struct TopologyRuntime {
    plan: TopologyPlan,
    db: Option<Arc<dyn Executor>>,
    runtime_token: CancellationToken,
    leases: Mutex<BTreeMap<String, DutyLease>>,
    peer_id: Mutex<Option<String>>,
    background: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl TopologyRuntime {
    /// Resolves the plan and, when leases are enabled, registers the peer and
    /// acquires the enabled duties. **Never fails the boot**: an unreachable
    /// store or a lost create race logs and leaves the duty unstarted (the
    /// worker is then skipped, never run without its lease).
    pub async fn start(
        cfg: &Config,
        db: Option<Arc<dyn Executor>>,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        Self::start_with_owner(cfg, db, shutdown, None).await
    }

    /// [`start`](Self::start) with an explicit owner id. Production leaves
    /// `None`; a live test that runs two runtimes in one process injects two
    /// distinct ids to simulate two processes.
    pub async fn start_with_owner(
        cfg: &Config,
        db: Option<Arc<dyn Executor>>,
        shutdown: CancellationToken,
        owner: Option<String>,
    ) -> Arc<Self> {
        let plan = TopologyPlan::resolve_with_owner(cfg, owner);
        for warning in &plan.warnings {
            tracing::warn!("{warning}");
        }
        tracing::info!("[TOPOLOGY] {}", plan.summary());
        let runtime_token = shutdown.child_token();
        let topology = Arc::new(TopologyRuntime {
            plan,
            db: db.clone(),
            runtime_token: runtime_token.clone(),
            leases: Mutex::new(BTreeMap::new()),
            peer_id: Mutex::new(None),
            background: Mutex::new(Vec::new()),
        });
        if !topology.plan.leases_enabled {
            tracing::debug!(
                "[TOPOLOGY] runtime.leases.enabled=false: duties run per process (legacy)"
            );
            return topology;
        }
        let Some(db) = db else {
            tracing::warn!(
                "[TOPOLOGY] leases enabled but the database is not connected: no duty will run"
            );
            return topology;
        };
        if let Err(err) = runtime::ensure_table(db.as_ref()).await {
            tracing::error!("[TOPOLOGY] runtime table unavailable: {err}");
            return topology;
        }
        if let Err(err) = lease::ensure_table(db.as_ref()).await {
            tracing::error!("[TOPOLOGY] runtime_lease table unavailable: {err}");
            return topology;
        }
        let registration = RuntimeRegistration::new(
            topology.plan.owner.clone(),
            host_name(),
            i64::from(std::process::id()),
            env!("CARGO_PKG_VERSION"),
            vec![topology.plan.role.as_str().to_string()],
            topology.plan.capabilities.clone(),
        );
        match runtime::register(db.as_ref(), &registration).await {
            Ok(peer) => {
                tracing::info!(
                    "[TOPOLOGY] peer={} roles={:?} capabilities={:?}",
                    peer.id,
                    peer.roles,
                    peer.capabilities
                );
                *topology.peer_id.lock().expect("peer id lock") = Some(peer.id);
            }
            Err(err) => tracing::warn!("[TOPOLOGY] peer registration failed: {err}"),
        }

        for duty in topology.plan.worker_duties() {
            topology.acquire(db.clone(), &duty).await;
        }
        topology.spawn_peer_heartbeat(db);
        topology
    }

    /// The resolved plan (tests and T2.4 status).
    pub fn plan(&self) -> &TopologyPlan {
        &self.plan
    }

    /// The peer id, when registered.
    pub fn peer_id(&self) -> Option<String> {
        self.peer_id.lock().expect("peer id lock").clone()
    }

    /// `true` when this process holds the duty (leases off = no exclusion).
    pub fn owns_duty(&self, duty: &str) -> bool {
        if !self.plan.leases_enabled {
            return self.plan.runs_worker_duty(duty);
        }
        self.leases
            .lock()
            .expect("lease map lock")
            .contains_key(duty)
    }

    /// The worker token for `duty`: `Some` when the role/duty allows it and,
    /// with leases on, this process holds the lease. `None` = do not start.
    pub fn worker_token(
        &self,
        duty: &str,
        shutdown: &CancellationToken,
    ) -> Option<CancellationToken> {
        if !self.plan.runs_worker_duty(duty) {
            tracing::debug!("[TOPOLOGY] duty={duty} disabled by role/duties");
            return None;
        }
        if !self.plan.leases_enabled {
            return Some(shutdown.child_token());
        }
        self.leases
            .lock()
            .expect("lease map lock")
            .get(duty)
            .map(|lease| lease.token.clone())
    }

    /// The log watcher token (role-gated; the per-source `log_ingest:<source>`
    /// lease is WQ-11 T4.1).
    pub fn ingest_token(&self, shutdown: &CancellationToken) -> Option<CancellationToken> {
        if !self.plan.runs_ingest() {
            tracing::debug!("[TOPOLOGY] log ingest disabled by role");
            return None;
        }
        Some(shutdown.child_token())
    }

    /// The lease record of a duty (observability, tests, T2.4).
    pub async fn lease(&self, duty: &str) -> Option<lease::Lease> {
        let db = self.db.as_ref()?;
        if !self.plan.leases_enabled {
            return None;
        }
        lease::read(db.as_ref(), duty).await.ok().flatten()
    }

    /// The WQ-10 T2.4 `runtime status` payload: this process, the resolved
    /// plan, every lease and every registered peer.
    ///
    /// Read-only and degrade-safe: a missing/unreachable DB yields empty
    /// `leases`/`peers` plus a `warnings` entry, never an error. With leases
    /// off (the embedded default) the lists are empty by design and `self`
    /// still carries the role/duties.
    pub async fn status(&self) -> crate::runtime_status::RuntimeStatus {
        use crate::runtime_status::{LeaseStatus, PeerStatus, RuntimeStatus, SelfStatus};

        let mut warnings = Vec::new();
        let mut leases = Vec::new();
        let mut peers = Vec::new();
        let peer_id = self.peer_id();
        if let Some(db) = &self.db {
            if self.plan.leases_enabled {
                match lease::list(db.as_ref()).await {
                    Ok(rows) => {
                        leases = rows
                            .into_iter()
                            .map(|lease| LeaseStatus {
                                duty: lease.duty,
                                owner: lease.owner.clone(),
                                epoch: lease.epoch,
                                expires_at: lease.expires_at,
                                heartbeat_at: lease.heartbeat_at,
                                held_by_self: lease.owner == self.plan.owner
                                    && lease
                                        .expires_at
                                        .map(|at| at > Datetime::now())
                                        .unwrap_or(false),
                            })
                            .collect();
                    }
                    Err(err) => warnings.push(format!("lease list failed: {err}")),
                }
                match runtime::list(db.as_ref()).await {
                    Ok(rows) => {
                        peers = rows
                            .into_iter()
                            .map(|peer| PeerStatus {
                                is_self: peer_id.as_deref() == Some(peer.id.as_str()),
                                id: peer.id,
                                host: peer.host,
                                pid: peer.pid,
                                version: peer.version,
                                roles: peer.roles,
                                capabilities: peer.capabilities,
                                started_at: peer.started_at,
                                last_seen: peer.last_seen,
                            })
                            .collect();
                    }
                    Err(err) => warnings.push(format!("peer list failed: {err}")),
                }
            }
        } else if self.plan.leases_enabled {
            warnings.push("leases enabled but the database is not connected".to_string());
        }
        let started_at = peers
            .iter()
            .find(|peer| peer.is_self)
            .and_then(|peer| peer.started_at);
        RuntimeStatus {
            generated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            role: self.plan.role.as_str().to_string(),
            this: SelfStatus {
                peer_id,
                owner: self.plan.owner.clone(),
                host: host_name(),
                pid: i64::from(std::process::id()),
                version: env!("CARGO_PKG_VERSION").to_string(),
                role: self.plan.role.as_str().to_string(),
                duties: self.plan.worker_duties(),
                capabilities: self.plan.capabilities.clone(),
                leases_enabled: self.plan.leases_enabled,
                schema_owner: self.plan.schema_owner,
                lease_secs: self.plan.lease_secs,
                heartbeat_secs: self.plan.heartbeat_secs,
                started_at,
            },
            leases,
            peers,
            warnings,
        }
    }

    async fn acquire(self: &Arc<Self>, db: Arc<dyn Executor>, duty: &str) {
        match lease::acquire(db.as_ref(), duty, &self.plan.owner, self.plan.lease_secs).await {
            Ok(Some(lease)) => {
                let token = self.runtime_token.child_token();
                let heartbeat = tokio::spawn(heartbeat_loop(
                    db,
                    duty.to_string(),
                    self.plan.owner.clone(),
                    lease.epoch,
                    self.plan.lease_secs,
                    self.plan.heartbeat_secs,
                    token.clone(),
                    self.runtime_token.clone(),
                ));
                self.leases.lock().expect("lease map lock").insert(
                    duty.to_string(),
                    DutyLease {
                        epoch: lease.epoch,
                        token,
                        heartbeat,
                    },
                );
                tracing::info!(
                    "[TOPOLOGY] duty={duty} owner={} epoch={} acquired",
                    self.plan.owner,
                    lease.epoch
                );
            }
            Ok(None) => tracing::info!(
                "[TOPOLOGY] duty={duty} owner={} held by another peer; not started",
                self.plan.owner
            ),
            Err(err) => {
                tracing::warn!("[TOPOLOGY] duty={duty} acquire failed (not started): {err}")
            }
        }
    }

    fn spawn_peer_heartbeat(self: &Arc<Self>, db: Arc<dyn Executor>) {
        let Some(peer_id) = self.peer_id() else {
            return;
        };
        let token = self.runtime_token.clone();
        let interval_secs = self.plan.heartbeat_secs.max(1);
        let prune_secs = (self.plan.lease_secs * 10).max(60);
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut ticks: u64 = 0;
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = ticker.tick() => {
                        match runtime::heartbeat(db.as_ref(), &peer_id).await {
                            Ok(true) => {}
                            Ok(false) => {
                                tracing::warn!(
                                    "[TOPOLOGY] peer {peer_id} disappeared (pruned?); \
                                     duties stay leased until the next boot"
                                );
                                break;
                            }
                            Err(err) => tracing::warn!(
                                "[TOPOLOGY] peer heartbeat failed: {err}"
                            ),
                        }
                        ticks += 1;
                        if ticks.is_multiple_of(prune_secs / interval_secs.max(1)) {
                            match runtime::prune_stale(db.as_ref(), prune_secs).await {
                                Ok(removed) if removed > 0 => tracing::info!(
                                    "[TOPOLOGY] pruned {removed} stale peer(s)"
                                ),
                                Ok(_) => {}
                                Err(err) => tracing::warn!(
                                    "[TOPOLOGY] peer prune failed: {err}"
                                ),
                            }
                        }
                    }
                }
            }
        });
        self.background
            .lock()
            .expect("background lock")
            .push(handle);
    }

    /// Graceful stop: cancel the duty tokens, release every lease with its
    /// epoch, deregister the peer and stop the heartbeats.
    pub async fn shutdown(&self) {
        self.runtime_token.cancel();
        let leases: Vec<(String, DutyLease)> = {
            let mut map = self.leases.lock().expect("lease map lock");
            std::mem::take(&mut *map).into_iter().collect()
        };
        if let Some(db) = self.db.as_ref() {
            for (duty, lease) in leases {
                match lease::release(db.as_ref(), &duty, &self.plan.owner, lease.epoch).await {
                    Ok(true) => tracing::info!(
                        "[TOPOLOGY] duty={duty} owner={} epoch={} released",
                        self.plan.owner,
                        lease.epoch
                    ),
                    Ok(false) => {
                        tracing::debug!("[TOPOLOGY] duty={duty} was already lost at release")
                    }
                    Err(err) => tracing::warn!("[TOPOLOGY] duty={duty} release failed: {err}"),
                }
                // The heartbeat selects on the cancelled token; bound the wait
                // so a stuck statement cannot delay the shutdown.
                if tokio::time::timeout(Duration::from_secs(2), lease.heartbeat)
                    .await
                    .is_err()
                {
                    tracing::debug!("[TOPOLOGY] duty={duty} heartbeat did not stop in 2s");
                }
            }
            if let Some(peer_id) = self.peer_id() {
                match runtime::deregister(db.as_ref(), &peer_id).await {
                    Ok(true) => tracing::info!("[TOPOLOGY] peer {peer_id} deregistered"),
                    Ok(false) => tracing::debug!("[TOPOLOGY] peer {peer_id} was already absent"),
                    Err(err) => tracing::warn!("[TOPOLOGY] peer deregister failed: {err}"),
                }
            }
        }
        let handles: Vec<tokio::task::JoinHandle<()>> = {
            let mut background = self.background.lock().expect("background lock");
            std::mem::take(&mut *background)
        };
        for handle in handles {
            handle.abort();
        }
    }
}

/// Renews one duty lease until the token cancels; zero rows = the lease was
/// lost, so the duty token is cancelled immediately (the worker stops).
#[allow(clippy::too_many_arguments)]
async fn heartbeat_loop(
    db: Arc<dyn Executor>,
    duty: String,
    owner: String,
    epoch: i64,
    lease_secs: u64,
    heartbeat_secs: u64,
    duty_token: CancellationToken,
    runtime_token: CancellationToken,
) {
    let mut ticker = tokio::time::interval(Duration::from_secs(heartbeat_secs.max(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = runtime_token.cancelled() => break,
            _ = ticker.tick() => {
                match lease::heartbeat(db.as_ref(), &duty, &owner, epoch, lease_secs).await {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(
                            "[TOPOLOGY] duty={duty} owner={owner} epoch={epoch} lease lost; \
                             stopping the duty"
                        );
                        duty_token.cancel();
                        break;
                    }
                    Err(err) => tracing::warn!(
                        "[TOPOLOGY] duty={duty} heartbeat failed (will retry): {err}"
                    ),
                }
            }
        }
    }
}

/// The host part of the peer identity (same source as [`runtime::owner_id`]).
fn host_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}

/// `Datetime` is re-exported here so tests can build lease timestamps without
/// depending on the driver crate directly.
pub type LeaseTimestamp = Datetime;

#[cfg(test)]
mod tests {
    use super::*;
    use ibis_core::config::{RuntimeAutoConfig, RuntimeWorkerConfig};

    fn config(role: &str) -> Config {
        let mut cfg = Config::default();
        cfg.runtime.role = role.to_string();
        cfg
    }

    #[test]
    fn the_default_plan_is_todays_behavior() {
        let plan = TopologyPlan::resolve(&Config::default());
        assert_eq!(plan.role, RuntimeRole::All);
        assert!(!plan.leases_enabled);
        assert_eq!(plan.worker_duties(), plan.duties);
        assert!(plan.runs_ingest());
        for duty in runtime::WORKER_DUTIES {
            assert!(plan.runs_worker_duty(duty), "{duty}");
        }
        assert!(plan.summary().contains("role=all"));
        assert!(plan.summary().contains("leases=false"));
    }

    #[test]
    fn mcp_and_ingest_roles_do_not_run_worker_duties() {
        let plan = TopologyPlan::resolve(&config("mcp"));
        assert!(plan.worker_duties().is_empty());
        assert!(!plan.runs_ingest());
        for duty in runtime::WORKER_DUTIES {
            assert!(!plan.runs_worker_duty(duty), "{duty}");
        }

        let plan = TopologyPlan::resolve(&config("ingest"));
        assert!(plan.worker_duties().is_empty());
        assert!(plan.runs_ingest());
    }

    #[test]
    fn worker_role_runs_duties_but_not_the_log_watcher() {
        let plan = TopologyPlan::resolve(&config("worker"));
        assert_eq!(plan.worker_duties(), plan.duties);
        assert!(!plan.runs_ingest());
    }

    #[test]
    fn explicit_duty_list_is_honored() {
        let mut cfg = config("worker");
        cfg.runtime.worker = RuntimeWorkerConfig {
            duties: vec!["notifications".to_string(), "polling".to_string()],
        };
        let plan = TopologyPlan::resolve(&cfg);
        assert_eq!(plan.worker_duties(), ["notifications", "polling"]);
        assert!(!plan.runs_worker_duty(CONSOLIDATION_DUTY));
    }

    #[test]
    fn auto_requires_the_worker_capability_and_respects_allow_heavy() {
        let mut cfg = config("auto");
        cfg.runtime.auto = RuntimeAutoConfig {
            capabilities: vec![],
            allow_heavy: false,
            ..Default::default()
        };
        let plan = TopologyPlan::resolve(&cfg);
        assert!(plan.worker_duties().is_empty(), "no worker capability");
        assert!(!plan.runs_ingest());

        cfg.runtime.auto.capabilities = vec!["worker".to_string()];
        let plan = TopologyPlan::resolve(&cfg);
        assert_eq!(plan.worker_duties(), ["notifications", "polling", "health"]);
        assert!(!plan.runs_worker_duty(CONSOLIDATION_DUTY));
        assert!(!plan.runs_worker_duty(BATCH_DUTY));
        assert!(!plan.runs_worker_duty(INDEXING_DUTY));
        assert!(plan.runs_worker_duty(runtime::HEALTH_DUTY));
        assert!(!plan.runs_ingest());

        cfg.runtime.auto.allow_heavy = true;
        cfg.runtime.auto.capabilities = vec!["worker".to_string(), "ingest".to_string()];
        let plan = TopologyPlan::resolve(&cfg);
        assert_eq!(plan.worker_duties(), plan.duties);
        assert!(plan.runs_ingest());
    }

    #[test]
    fn unknown_role_falls_back_to_all_with_a_warning() {
        let plan = TopologyPlan::resolve(&config("banana"));
        assert_eq!(plan.role, RuntimeRole::All);
        assert!(
            plan.warnings
                .iter()
                .any(|warning| warning.contains("runtime.role")),
            "{:?}",
            plan.warnings
        );
    }

    #[test]
    fn lease_clamps_are_reported() {
        let mut cfg = Config::default();
        cfg.runtime.leases.enabled = true;
        cfg.runtime.leases.lease_secs = 1;
        cfg.runtime.leases.heartbeat_secs = 999;
        let plan = TopologyPlan::resolve(&cfg);
        assert!(plan.leases_enabled);
        assert_eq!(plan.lease_secs, 10);
        assert_eq!(plan.heartbeat_secs, 5);
        assert!(plan.warnings.iter().any(|w| w.contains("lease_secs")));
        assert!(plan.warnings.iter().any(|w| w.contains("heartbeat_secs")));
    }
}
