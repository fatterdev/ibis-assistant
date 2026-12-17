//! WQ-10 T1.2 — schema/migration owner bootstrap with the version gate.
//!
//! [`bootstrap_schema`] replaces the unconditional
//! `store_dimension` + `init_schema` + `migrate` sequence at boot:
//!
//! - **leases disabled** (default) or `schema_owner=false`: today's path —
//!   every process applies the dimension record, the DDL and the migrations,
//!   and **no** `min_client_version` is written. Embedded behavior is
//!   unchanged.
//! - **leases enabled + `schema_owner=true`**: the `schema` lease elects one
//!   owner. The owner checks the version gate *before any write*, then runs
//!   `store_dimension` → `init_schema` → `migrate` → `record_min_client_version`
//!   and releases. Everyone else is a reader: a bounded wait, then the gate and
//!   `migration:current >= latest_version()` are verified and the recorded
//!   store dimension is read (never written).
//!
//! Liveness: the lease expires after `lease_secs`, so a crashed owner is
//! replaced by the next client after expiry (epoch fencing makes the dead
//! owner's heartbeat/release no-ops). Correctness of "exactly one DDL pass":
//! the reader fast path runs **before** every acquisition, and a client that
//! acquires re-checks the store under the lease — a completed owner records
//! `min_client_version` strictly before releasing, so an acquirer that races
//! the release sees a bootstrapped store and joins as a reader instead of
//! re-running the DDL.
//!
//! Heartbeat: while owner, a background task renews the lease. A lost lease
//! (zero rows on the fenced heartbeat) stops the owner before it records
//! `min_client_version`; the final record is additionally fenced by a
//! synchronous heartbeat, so a boot that cannot prove ownership fails with
//! [`DbError::LeaseLost`] instead of writing the gate under a stolen lease.
//! The lease is released on every owner exit path (best effort).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ibis_core::config::{
    RUNTIME_LEASE_HEARTBEAT_DEFAULT, RUNTIME_LEASE_SECS_DEFAULT, RUNTIME_LEASE_SECS_MAX,
    RUNTIME_LEASE_SECS_MIN,
};

use crate::error::DbError;
use crate::executor::Executor;
use crate::lease::{self, Lease, SCHEMA_DUTY};
use crate::runtime::owner_id;
use crate::{migrate, schema};

/// Default bounded wait for the schema owner before giving up (seconds).
pub const SCHEMA_OWNER_WAIT_DEFAULT: Duration = Duration::from_secs(60);
/// Default poll interval while waiting for the owner.
pub const SCHEMA_OWNER_POLL_DEFAULT: Duration = Duration::from_millis(250);

/// Which path brought the schema up (the `[TOPOLOGY] schema=…` value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaRole {
    /// Leases disabled (or `schema_owner=false`): every client applies the DDL.
    Legacy,
    /// Held the `schema` lease and applied the DDL/migrations.
    Owner,
    /// Another client owned the schema; the store was verified and joined.
    Reader,
}

impl SchemaRole {
    /// Frozen `[TOPOLOGY]` value.
    pub fn as_str(self) -> &'static str {
        match self {
            SchemaRole::Legacy => "legacy",
            SchemaRole::Owner => "owner",
            SchemaRole::Reader => "reader",
        }
    }
}

/// Inputs for [`bootstrap_schema`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapOptions {
    /// `runtime.leases.enabled` (default `false`).
    pub leases_enabled: bool,
    /// `runtime.leases.schema_owner` (default `true`); inert while leases are
    /// disabled.
    pub schema_owner: bool,
    /// `runtime.leases.lease_secs`, clamped to `RUNTIME_LEASE_SECS_MIN..=MAX`.
    pub lease_secs: u64,
    /// `runtime.leases.heartbeat_secs`, clamped to `1..=lease_secs/2`.
    pub heartbeat_secs: u64,
    /// `ai.embedding.dimensions`: the dimension the DDL must use.
    pub embedding_dimension: usize,
    /// The running ibis version (`CARGO_PKG_VERSION`), checked against
    /// `migration:min_client_version` and recorded by the owner.
    pub client_version: String,
    /// Bounded wait for another client's schema bootstrap.
    pub owner_wait: Duration,
    /// Poll interval while waiting for the owner.
    pub poll_interval: Duration,
    /// Test/override owner id. Production leaves `None`, so the process-wide
    /// [`crate::runtime::owner_id`] is used; a live two-client test sets two
    /// distinct ids to simulate two processes (the owner id is intentionally
    /// one value per process, shared by the peer row and every lease).
    pub owner: Option<String>,
}

impl Default for BootstrapOptions {
    fn default() -> Self {
        BootstrapOptions {
            leases_enabled: false,
            schema_owner: true,
            lease_secs: RUNTIME_LEASE_SECS_DEFAULT,
            heartbeat_secs: RUNTIME_LEASE_HEARTBEAT_DEFAULT,
            embedding_dimension: schema::EMBEDDING_DIMENSION,
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            owner_wait: SCHEMA_OWNER_WAIT_DEFAULT,
            poll_interval: SCHEMA_OWNER_POLL_DEFAULT,
            owner: None,
        }
    }
}

impl BootstrapOptions {
    /// Applies the E16 clamps (same policy as `RuntimeLeaseConfig::resolve`),
    /// returning the effective options plus one warning per clamped value.
    pub fn resolve(mut self) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let lease_secs = self
            .lease_secs
            .clamp(RUNTIME_LEASE_SECS_MIN, RUNTIME_LEASE_SECS_MAX);
        if lease_secs != self.lease_secs {
            warnings.push(format!(
                "runtime.leases.lease_secs: {} out of range, using {lease_secs}",
                self.lease_secs
            ));
        }
        let max_heartbeat = (lease_secs / 2).max(1);
        let heartbeat_secs = self.heartbeat_secs.clamp(1, max_heartbeat);
        if heartbeat_secs != self.heartbeat_secs {
            warnings.push(format!(
                "runtime.leases.heartbeat_secs: {} out of range, using {heartbeat_secs}",
                self.heartbeat_secs
            ));
        }
        self.lease_secs = lease_secs;
        self.heartbeat_secs = heartbeat_secs;
        (self, warnings)
    }
}

/// Result of [`bootstrap_schema`].
#[derive(Debug, Clone)]
pub struct BootstrapReport {
    pub role: SchemaRole,
    /// Embedding dimension the store uses (equal to the configured one on
    /// every success path).
    pub dimension: usize,
    /// `migration:current` after the boot; `None` only when the legacy path's
    /// `migrate` failed (today's warn-and-continue behavior).
    pub migration_version: Option<i64>,
    /// The lease this client held (owner) — observability and tests.
    pub lease: Option<Lease>,
}

/// Brings the schema up according to `options`.
///
/// A version-gate refusal ([`DbError::ClientVersionTooOld`]), an owner timeout
/// ([`DbError::SchemaOwnerTimeout`]) and a lost lease ([`DbError::LeaseLost`])
/// are errors the caller must surface, never degrade silently.
pub async fn bootstrap_schema(
    exec: Arc<dyn Executor>,
    options: &BootstrapOptions,
) -> Result<BootstrapReport, DbError> {
    let (options, warnings) = options.clone().resolve();
    for warning in &warnings {
        tracing::warn!("{warning}");
    }

    if !options.leases_enabled || !options.schema_owner {
        tracing::info!(
            "[TOPOLOGY] schema=legacy leases_enabled={} schema_owner={}: \
             every client applies the DDL",
            options.leases_enabled,
            options.schema_owner
        );
        return legacy_bootstrap(exec.as_ref(), &options).await;
    }
    leased_bootstrap(exec, &options).await
}

/// Today's path: dimension, DDL, migrations — tolerating `init_schema` and
/// `migrate` failures with a warning, exactly like the pre-T1.2 assembly. No
/// `min_client_version` is written (the store stays readable by older clients).
async fn legacy_bootstrap(
    exec: &dyn Executor,
    options: &BootstrapOptions,
) -> Result<BootstrapReport, DbError> {
    let dimension = schema::store_dimension(exec, options.embedding_dimension).await?;
    if let Err(err) = schema::init_schema_with_dimension(exec, dimension).await {
        tracing::warn!("Database schema initialization warning: {err}");
    }
    let migration_version = match migrate::migrate(exec).await {
        Ok(version) => Some(version),
        Err(err) => {
            tracing::warn!("Database migration warning: {err}");
            None
        }
    };
    Ok(BootstrapReport {
        role: SchemaRole::Legacy,
        dimension,
        migration_version,
        lease: None,
    })
}

async fn leased_bootstrap(
    exec: Arc<dyn Executor>,
    options: &BootstrapOptions,
) -> Result<BootstrapReport, DbError> {
    lease::ensure_table(exec.as_ref()).await?;
    // The reader verifies `migration:current`/`min_client_version` while the
    // owner may still be working: 4.0 errors on SELECT from a missing table.
    migrate::ensure_migration_table(exec.as_ref()).await?;

    let owner = options.owner.clone().unwrap_or_else(owner_id);
    let started = Instant::now();
    loop {
        // Reader fast path (before every acquisition): a store that another
        // owner already bootstrapped is joined without any DDL.
        if let Some(report) = reader_check(exec.as_ref(), options).await? {
            tracing::info!("[TOPOLOGY] schema=reader (store already bootstrapped)");
            return Ok(report);
        }

        if let Some(lease) =
            lease::acquire(exec.as_ref(), SCHEMA_DUTY, &owner, options.lease_secs).await?
        {
            // Re-check under the lease: the previous owner records
            // `min_client_version` strictly before releasing, so if the store
            // completed while we were acquiring, joining as a reader is correct
            // and avoids a second DDL pass.
            if let Some(report) = reader_check(exec.as_ref(), options).await? {
                release_best_effort(exec.as_ref(), &lease).await;
                tracing::info!("[TOPOLOGY] schema=reader (bootstrapped while acquiring)");
                return Ok(report);
            }
            return owner_bootstrap(exec, options, lease).await;
        }

        let waited = started.elapsed();
        if waited >= options.owner_wait {
            return Err(DbError::SchemaOwnerTimeout {
                duty: SCHEMA_DUTY.to_string(),
                waited,
            });
        }
        tokio::time::sleep(options.poll_interval).await;
    }
}

/// Verifies a store another client bootstrapped. `Ok(None)` = not ready yet
/// (owner still working); `Err` = the store is ready but this client is not
/// allowed to use it.
async fn reader_check(
    exec: &dyn Executor,
    options: &BootstrapOptions,
) -> Result<Option<BootstrapReport>, DbError> {
    // Gate first: an old client is refused even while the owner is still
    // running, instead of waiting out the whole timeout.
    let Some(min) = migrate::check_min_client_version(exec, &options.client_version).await? else {
        return Ok(None);
    };
    let current = migrate::current_version(exec).await?;
    if current < migrate::latest_version() {
        return Ok(None);
    }
    let Some(dimension) = schema::read_store_dimension(exec).await? else {
        return Ok(None);
    };
    if dimension != options.embedding_dimension {
        return Err(DbError::EmbeddingDimensionMismatch {
            store: dimension,
            configured: options.embedding_dimension,
        });
    }
    tracing::debug!(
        "[TOPOLOGY] schema reader verified min_client_version={min} migration={current} \
         dimension={dimension}"
    );
    Ok(Some(BootstrapReport {
        role: SchemaRole::Reader,
        dimension,
        migration_version: Some(current),
        lease: None,
    }))
}

async fn owner_bootstrap(
    exec: Arc<dyn Executor>,
    options: &BootstrapOptions,
    lease: Lease,
) -> Result<BootstrapReport, DbError> {
    tracing::info!(
        "[TOPOLOGY] schema=owner acquired duty={SCHEMA_DUTY} owner={} epoch={} \
         lease={}s heartbeat={}s",
        lease.owner,
        lease.epoch,
        options.lease_secs,
        options.heartbeat_secs
    );
    let heartbeat = Heartbeat::start(exec.clone(), &lease, options);
    let result = owner_apply(exec.as_ref(), options, &lease, &heartbeat).await;
    heartbeat.stop().await;
    release_best_effort(exec.as_ref(), &lease).await;
    result
}

async fn owner_apply(
    exec: &dyn Executor,
    options: &BootstrapOptions,
    lease: &Lease,
    heartbeat: &Heartbeat,
) -> Result<BootstrapReport, DbError> {
    // The gate runs BEFORE any write: an old client must never touch a schema
    // written by a newer one.
    if let Some(min) = migrate::check_min_client_version(exec, &options.client_version).await? {
        tracing::info!(
            "[TOPOLOGY] schema gate: min_client_version={min} client={}",
            options.client_version
        );
    }

    let dimension = schema::store_dimension(exec, options.embedding_dimension).await?;
    schema::init_schema_with_dimension(exec, dimension).await?;
    let version = migrate::migrate(exec).await?;

    // Fence before recording the gate: a synchronous heartbeat proves the
    // lease is still ours (the background task only sets a flag).
    heartbeat.ensure_held(exec, options.lease_secs).await?;
    migrate::record_min_client_version(exec, &options.client_version).await?;

    tracing::info!(
        "[TOPOLOGY] schema=owner applied dimension={dimension} migration={version} \
         min_client_version={} epoch={}",
        options.client_version,
        lease.epoch
    );
    Ok(BootstrapReport {
        role: SchemaRole::Owner,
        dimension,
        migration_version: Some(version),
        lease: Some(lease.clone()),
    })
}

async fn release_best_effort(exec: &dyn Executor, lease: &Lease) {
    match lease::release(exec, SCHEMA_DUTY, &lease.owner, lease.epoch).await {
        Ok(true) => {
            tracing::debug!(
                "[TOPOLOGY] schema lease released owner={} epoch={}",
                lease.owner,
                lease.epoch
            );
        }
        Ok(false) => {
            tracing::warn!(
                "[TOPOLOGY] schema lease release matched no rows (owner={} epoch={}): \
                 the lease was already lost",
                lease.owner,
                lease.epoch
            );
        }
        Err(err) => {
            tracing::warn!("[TOPOLOGY] schema lease release failed (best effort): {err}");
        }
    }
}

/// Background heartbeat for the owner lease.
struct Heartbeat {
    lost: Arc<AtomicBool>,
    stop: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
    owner: String,
    epoch: i64,
}

impl Heartbeat {
    fn start(exec: Arc<dyn Executor>, lease: &Lease, options: &BootstrapOptions) -> Self {
        let lost = Arc::new(AtomicBool::new(false));
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        let flag = lost.clone();
        let owner = lease.owner.clone();
        let epoch = lease.epoch;
        let lease_secs = options.lease_secs;
        let interval = Duration::from_secs(options.heartbeat_secs.max(1));
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The acquisition just refreshed `expires_at`: skip the immediate
            // first tick and heartbeat only after a full interval.
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = stopped.changed() => return,
                    _ = ticker.tick() => {
                        match lease::heartbeat(
                            exec.as_ref(),
                            SCHEMA_DUTY,
                            &owner,
                            epoch,
                            lease_secs,
                        )
                        .await
                        {
                            Ok(true) => {}
                            Ok(false) => {
                                tracing::error!(
                                    "[TOPOLOGY] schema lease lost duty={SCHEMA_DUTY} \
                                     owner={owner} epoch={epoch}"
                                );
                                flag.store(true, Ordering::SeqCst);
                                return;
                            }
                            // Transient DB errors are retried: the lease may
                            // still be ours, and the synchronous fence before
                            // the gate write decides for real.
                            Err(err) => tracing::warn!(
                                "[TOPOLOGY] schema lease heartbeat failed (retrying): {err}"
                            ),
                        }
                    }
                }
            }
        });
        Heartbeat {
            lost,
            stop,
            handle,
            owner: lease.owner.clone(),
            epoch: lease.epoch,
        }
    }

    fn lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    /// Synchronous fence: `Ok` only when this client still holds `owner`+`epoch`.
    async fn ensure_held(&self, exec: &dyn Executor, lease_secs: u64) -> Result<(), DbError> {
        if self.lost() {
            return Err(self.lease_lost());
        }
        let held = lease::heartbeat(exec, SCHEMA_DUTY, &self.owner, self.epoch, lease_secs).await?;
        if held {
            return Ok(());
        }
        self.lost.store(true, Ordering::SeqCst);
        Err(self.lease_lost())
    }

    fn lease_lost(&self) -> DbError {
        DbError::LeaseLost {
            duty: SCHEMA_DUTY.to_string(),
            owner: self.owner.clone(),
            epoch: self.epoch,
        }
    }

    async fn stop(self) {
        let _ = self.stop.send(true);
        let _ = self.handle.await;
    }
}

// The owner id is shared with the `runtime` peer registry
// (`crate::runtime::owner_id`), so a lease holder and its peer row carry the
// same identity.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_options_are_unchanged_by_the_clamps() {
        let options = BootstrapOptions::default();
        assert!(!options.leases_enabled, "leases stay off by default");
        assert!(options.schema_owner, "schema_owner defaults to true");
        let (resolved, warnings) = options.resolve();
        assert_eq!(resolved.lease_secs, 30);
        assert_eq!(resolved.heartbeat_secs, 10);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn lease_secs_clamps_to_the_e16_range() {
        let too_small = BootstrapOptions {
            lease_secs: 1,
            ..BootstrapOptions::default()
        };
        let (resolved, warnings) = too_small.resolve();
        assert_eq!(resolved.lease_secs, RUNTIME_LEASE_SECS_MIN);
        assert!(
            warnings.iter().any(|w| w.contains("lease_secs")),
            "{warnings:?}"
        );

        let too_large = BootstrapOptions {
            lease_secs: 10_000,
            ..BootstrapOptions::default()
        };
        let (resolved, warnings) = too_large.resolve();
        assert_eq!(resolved.lease_secs, RUNTIME_LEASE_SECS_MAX);
        assert!(
            warnings.iter().any(|w| w.contains("lease_secs")),
            "{warnings:?}"
        );
    }

    #[test]
    fn heartbeat_clamps_to_half_the_lease() {
        let options = BootstrapOptions {
            lease_secs: 10,
            heartbeat_secs: 9,
            ..BootstrapOptions::default()
        };
        let (resolved, warnings) = options.resolve();
        assert_eq!(resolved.heartbeat_secs, 5);
        assert!(
            warnings.iter().any(|w| w.contains("heartbeat_secs")),
            "{warnings:?}"
        );

        let zero = BootstrapOptions {
            lease_secs: 10,
            heartbeat_secs: 0,
            ..BootstrapOptions::default()
        };
        let (resolved, warnings) = zero.resolve();
        assert_eq!(resolved.heartbeat_secs, 1);
        assert!(
            warnings.iter().any(|w| w.contains("heartbeat_secs")),
            "{warnings:?}"
        );
    }

    #[test]
    fn schema_role_values_are_frozen() {
        assert_eq!(SchemaRole::Legacy.as_str(), "legacy");
        assert_eq!(SchemaRole::Owner.as_str(), "owner");
        assert_eq!(SchemaRole::Reader.as_str(), "reader");
    }

    #[test]
    fn owner_id_is_stable_and_namespaced() {
        let first = owner_id();
        let second = owner_id();
        assert_eq!(first, second, "one owner id per process boot");
        assert!(
            first.contains(&std::process::id().to_string()),
            "the pid is part of the owner id: {first}"
        );
        assert_eq!(first.split(':').count(), 3, "host:pid:uuid8 shape: {first}");
    }
}
