//! WQ-14 T2.1 - the `auto_safe` executor (spec sections 8.4 and 9).
//!
//! The executor consumes the open `health_advice` rows produced by the T1.5
//! engine and executes **only** the five whitelisted actions:
//!
//! | action | effect |
//! |---|---|
//! | `prune_expired_caches` | `DELETE` expired `embedding_cache` / `llm_response_cache` |
//! | `prune_access_log` | `DELETE` `memory_access` past `memory.dynamics.access_log.retention_days` |
//! | `prune_health_samples` | `DELETE` `metric_sample` / `health_snapshot` past health retention |
//! | `requeue_expired_tasks` | requeue expired leases with budget left, never `cancel_requested` |
//! | `incremental_ingest` | enqueue one stale repo per tick through the existing ingestion manager |
//!
//! Safety properties (spec section 9):
//! - every precondition is checked before any write: `health.enabled=true`,
//!   `health.advice.mode=auto_safe`, `dry_run=false`, the rule is `auto_safe`
//!   with `confidence >= 0.3`, the advice is still open/acknowledged and the
//!   rule state is active;
//! - DB-contending actions defer while a heavy `task` is running; the requeue
//!   action is exempt because that is its subject;
//! - one bounded tick: at most [`MAX_ACTIONS_PER_TICK`] advice, one incremental
//!   ingest, a per-action timeout and a fail-open error path;
//! - audit: the advice becomes `applied` with `applied_at` and a
//!   `HealthOutcome{before,after,delta,verdict,applied_by:"auto_safe"}`; one
//!   content-free `health_action` log line (target `health`);
//! - idempotent: the advice lifecycle prevents a second execution, and every
//!   SQL statement is naturally idempotent on the same state;
//! - never automatic: no memory/review/config/provider change, no plugin-log
//!   rotation, no vacuum, and no cancellation of a running task.
//!
//! The executor never runs on the request path; the collector calls it after a
//! committed snapshot + advice evaluation, before the resource notification.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use ibis_core::config::Config;
use ibis_core::health::{
    AdviceRuleId, AdviceStatus, HealthActionKind, HealthAdvice, HealthAdviceMode,
    HealthAdviceState, HealthOutcome, MetricName, OutcomeVerdict,
};
use ibis_db::executor::{Executor, QueryOutcome, Vars};
use ibis_db::value::Value;
use ibis_optimization::tasks::{recovery_decision, RecoveryDecision, TaskPolicy, TaskStatus};
use ibis_search::rows;

use super::advice;
use super::rules::{self, AdviceRule, ResolvedRule};

/// Hard cap on advice handled in one collector tick.
pub const MAX_ACTIONS_PER_TICK: usize = 5;
/// Per-action wall-clock bound. A timed-out action is retried on a later tick;
/// the SQL is idempotent.
pub const ACTION_TIMEOUT_SECS: u64 = 30;
/// A skipped/failed/dry-run advice is not retried before this window, so a
/// persistent precondition failure cannot log once per light tick.
pub const ATTEMPT_COOLDOWN_SECS: u64 = 300;
/// Confidence floor below which a rule degrades to `advise` (spec section 8.4).
pub const MIN_CONFIDENCE: f64 = 0.3;
/// Actor recorded in `health_advice.outcome.applied_by`.
pub const AUTO_SAFE_ACTOR: &str = "auto_safe";

/// Why an action did not run (closed, content-free vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionReason {
    HealthDisabled,
    ModeOff,
    ModeAdvise,
    NoAction,
    RuleDisabled,
    RuleAdvise,
    NotAutoSafe,
    ActionMismatch,
    LowConfidence,
    NotActive,
    NotOpen,
    Expired,
    HeavyRunning,
    OneRepoPerTick,
    DailyCap,
    AutoIngestDisabled,
    IngestUnavailable,
    WorkspaceUnresolved,
    WorkspaceMissing,
    RepoUnresolved,
    Timeout,
    DbError,
    ApplyFailed,
    NotDue,
}

impl ActionReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            ActionReason::HealthDisabled => "health_disabled",
            ActionReason::ModeOff => "mode_off",
            ActionReason::ModeAdvise => "mode_advise",
            ActionReason::NoAction => "no_action",
            ActionReason::RuleDisabled => "rule_disabled",
            ActionReason::RuleAdvise => "rule_advise",
            ActionReason::NotAutoSafe => "not_auto_safe",
            ActionReason::ActionMismatch => "action_mismatch",
            ActionReason::LowConfidence => "low_confidence",
            ActionReason::NotActive => "not_active",
            ActionReason::NotOpen => "not_open",
            ActionReason::Expired => "expired",
            ActionReason::HeavyRunning => "heavy_running",
            ActionReason::OneRepoPerTick => "one_repo_per_tick",
            ActionReason::DailyCap => "daily_cap",
            ActionReason::AutoIngestDisabled => "auto_ingest_disabled",
            ActionReason::IngestUnavailable => "ingest_unavailable",
            ActionReason::WorkspaceUnresolved => "workspace_unresolved",
            ActionReason::WorkspaceMissing => "workspace_missing",
            ActionReason::RepoUnresolved => "repo_unresolved",
            ActionReason::Timeout => "timeout",
            ActionReason::DbError => "db_error",
            ActionReason::ApplyFailed => "apply_failed",
            ActionReason::NotDue => "not_due",
        }
    }
}

/// Outcome of one advice attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionDisposition {
    /// The action ran and the advice is now `applied`.
    Applied,
    /// `dry_run=true`: the plan was logged, nothing changed.
    DryRun,
    /// A transient precondition (heavy task, one-repo/tick) defers the action.
    Deferred,
    /// A permanent precondition or missing entry point: nothing changed.
    Skipped,
    /// The action or the audit failed; the advice stays open.
    Failed,
}

impl ActionDisposition {
    pub const fn as_str(self) -> &'static str {
        match self {
            ActionDisposition::Applied => "applied",
            ActionDisposition::DryRun => "dry_run",
            ActionDisposition::Deferred => "deferred",
            ActionDisposition::Skipped => "skipped",
            ActionDisposition::Failed => "failed",
        }
    }
}

/// One content-free audit line for a single advice attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionReport {
    pub rule: AdviceRuleId,
    pub action: HealthActionKind,
    pub project: Option<String>,
    pub dedupe_key: String,
    pub disposition: ActionDisposition,
    /// Rows touched (or planned, for a dry-run).
    pub rows: u64,
    pub before: f64,
    pub after: f64,
    pub verdict: OutcomeVerdict,
    pub duration_ms: u64,
    pub reason: Option<ActionReason>,
    /// True when the action could only be partially executed (e.g. the
    /// incremental-ingest entry point is unavailable).
    pub partial: bool,
}

/// Result of one executor tick.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoSafeOutcome {
    pub enabled: bool,
    pub mode: HealthAdviceMode,
    pub dry_run: bool,
    pub reports: Vec<ActionReport>,
}

impl Default for AutoSafeOutcome {
    fn default() -> Self {
        AutoSafeOutcome {
            enabled: true,
            mode: HealthAdviceMode::AutoSafe,
            dry_run: false,
            reports: Vec::new(),
        }
    }
}

/// Enqueues one incremental ingest. The production implementation uses the
/// existing `ProjectIngestionManager`; tests use a recording fake. The trait is
/// synchronous because the queue itself is non-blocking.
pub trait IngestSink: Send + Sync {
    fn enqueue(&self, project: &str) -> Result<(), ActionReason>;
}

/// Production sink: the same ingestion manager used by
/// `update_project_status` / the MCP ingest tools.
pub struct StateIngestSink {
    state: std::sync::Arc<crate::state::AppState>,
}

impl StateIngestSink {
    pub fn new(state: std::sync::Arc<crate::state::AppState>) -> Self {
        StateIngestSink { state }
    }
}

impl IngestSink for StateIngestSink {
    fn enqueue(&self, project: &str) -> Result<(), ActionReason> {
        let cfg = self.state.config();
        let resolved = ibis_core::workspace::resolve(&cfg, project)
            .map_err(|_| ActionReason::WorkspaceUnresolved)?;
        if !resolved.owned && !Path::new(&resolved.path).is_dir() {
            return Err(ActionReason::WorkspaceMissing);
        }
        let project_key = self.state.project_key(project);
        let Some(repo_id) = ibis_db::ids::canonical_repo_ref(&project_key) else {
            return Err(ActionReason::RepoUnresolved);
        };
        let (origin_url, branch, commit) = {
            let sessions = self.state.sessions.lock().unwrap();
            sessions
                .get(project)
                .or_else(|| sessions.get(&resolved.name))
                .map(|session| {
                    (
                        session.origin_url.clone(),
                        session.branch.clone(),
                        session.commit.clone(),
                    )
                })
                .unwrap_or_default()
        };
        self.state
            .ingestion
            .enqueue(ibis_ingest_dynamic::queue::IngestionJob {
                project_name: cfg.project_key(project),
                repo_id,
                origin_url,
                branch,
                commit,
                on_sync_done: None,
                on_complete: None,
            });
        Ok(())
    }
}

/// Pure decision for one advice, before any DB write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionDecision {
    /// Execute now (or log the plan when `dry_run`).
    Ready,
    /// A transient condition: retry on the next tick without a cooldown.
    Defer(ActionReason),
    /// A permanent condition: record a cooldown and do not retry immediately.
    Skip(ActionReason),
}

/// Inputs for [`decide`]. `heavy_running` is the `task` running count;
/// `ingest` carries the incremental-ingest gates.
#[derive(Debug, Clone, Copy)]
pub struct DecisionInputs {
    pub enabled: bool,
    pub mode: HealthAdviceMode,
    pub heavy_running: bool,
    pub ingest_available: bool,
    pub ingest_allowed: bool,
    pub ingest_daily_cap: u32,
    pub ingest_applied_24h: u64,
    pub ingest_started_this_tick: bool,
}

/// Pure precondition table. It performs no I/O; the caller resolves the
/// `HealthAdviceState` confidence and the running-task/ingest counters.
pub fn decide(
    advice: &HealthAdvice,
    rule: &AdviceRule,
    resolved: &ResolvedRule,
    state: &HealthAdviceState,
    inputs: &DecisionInputs,
    now: DateTime<Utc>,
) -> ActionDecision {
    if !inputs.enabled {
        return ActionDecision::Skip(ActionReason::HealthDisabled);
    }
    match inputs.mode {
        HealthAdviceMode::Off => return ActionDecision::Skip(ActionReason::ModeOff),
        HealthAdviceMode::Advise => return ActionDecision::Skip(ActionReason::ModeAdvise),
        HealthAdviceMode::AutoSafe => {}
    }
    if !resolved.enabled {
        return ActionDecision::Skip(ActionReason::RuleDisabled);
    }
    if resolved.mode != HealthAdviceMode::AutoSafe {
        return ActionDecision::Skip(ActionReason::RuleAdvise);
    }
    if !rule.auto_safe {
        return ActionDecision::Skip(ActionReason::NotAutoSafe);
    }
    let Some(action) = &advice.action else {
        return ActionDecision::Skip(ActionReason::NoAction);
    };
    if !action.kind.is_auto_safe() {
        return ActionDecision::Skip(ActionReason::NotAutoSafe);
    }
    if !action_allowed(rule.id, action.kind) {
        return ActionDecision::Skip(ActionReason::ActionMismatch);
    }
    if !matches!(
        advice.status,
        AdviceStatus::Open | AdviceStatus::Acknowledged
    ) {
        return ActionDecision::Skip(ActionReason::NotOpen);
    }
    if advice
        .expires_at
        .as_deref()
        .and_then(parse_ts)
        .map(|at| at <= now)
        .unwrap_or(false)
    {
        return ActionDecision::Skip(ActionReason::Expired);
    }
    let key = advice::state_key(advice.rule, advice.scope, advice.project.as_deref());
    let (active, confidence) = state
        .rules
        .get(&key)
        .map(|rule_state| (rule_state.active, rule_state.confidence))
        .unwrap_or((true, 1.0));
    if !active {
        return ActionDecision::Skip(ActionReason::NotActive);
    }
    if confidence < MIN_CONFIDENCE {
        return ActionDecision::Skip(ActionReason::LowConfidence);
    }

    match action.kind {
        HealthActionKind::RequeueExpiredTasks => ActionDecision::Ready,
        HealthActionKind::PruneExpiredCaches
        | HealthActionKind::PruneAccessLog
        | HealthActionKind::PruneHealthSamples => {
            if inputs.heavy_running {
                ActionDecision::Defer(ActionReason::HeavyRunning)
            } else {
                ActionDecision::Ready
            }
        }
        HealthActionKind::IncrementalIngest => {
            if !inputs.ingest_allowed {
                return ActionDecision::Skip(ActionReason::AutoIngestDisabled);
            }
            if !inputs.ingest_available {
                return ActionDecision::Skip(ActionReason::IngestUnavailable);
            }
            if inputs.ingest_daily_cap == 0
                || inputs.ingest_applied_24h >= u64::from(inputs.ingest_daily_cap)
            {
                return ActionDecision::Skip(ActionReason::DailyCap);
            }
            if inputs.ingest_started_this_tick {
                return ActionDecision::Defer(ActionReason::OneRepoPerTick);
            }
            if inputs.heavy_running {
                ActionDecision::Defer(ActionReason::HeavyRunning)
            } else {
                ActionDecision::Ready
            }
        }
        HealthActionKind::Manual => ActionDecision::Skip(ActionReason::NotAutoSafe),
    }
}

/// The action kinds an auto-safe rule may carry. The rule table's `action` is
/// the default the T1.5 evaluator writes; `storage_growth` owns the whole
/// storage-maintenance family (cache, access log, health series), so a manual
/// or legacy advice may select any of the three prune actions. Every kind here
/// is already in the [`HealthActionKind::is_auto_safe`] whitelist.
pub fn action_allowed(rule: AdviceRuleId, kind: HealthActionKind) -> bool {
    match rule {
        AdviceRuleId::StorageGrowth => matches!(
            kind,
            HealthActionKind::PruneExpiredCaches
                | HealthActionKind::PruneAccessLog
                | HealthActionKind::PruneHealthSamples
        ),
        AdviceRuleId::TaskStuck => kind == HealthActionKind::RequeueExpiredTasks,
        AdviceRuleId::StaleIndex => kind == HealthActionKind::IncrementalIngest,
        _ => false,
    }
}

/// Executes at most one bounded tick of `auto_safe` actions.
#[derive(Debug, Default)]
pub struct AutoSafeExecutor {
    /// `dedupe_key -> last skipped/failed/dry-run attempt`. Kept bounded by
    /// pruning entries older than [`ATTEMPT_COOLDOWN_SECS`] on every write.
    last_attempt: Mutex<BTreeMap<String, Instant>>,
}

impl AutoSafeExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs one tick. Never returns an error: a DB/precondition failure is a
    /// report (or a warning) and the collector continues.
    pub async fn run_once(
        &self,
        db: &dyn Executor,
        cfg: &Config,
        ingest: Option<&dyn IngestSink>,
    ) -> AutoSafeOutcome {
        let (mode, _) = cfg.health.advice.resolved_mode();
        let mut outcome = AutoSafeOutcome {
            enabled: cfg.health.enabled,
            mode,
            dry_run: cfg.health.advice.dry_run,
            reports: Vec::new(),
        };
        if !cfg.health.enabled {
            return outcome;
        }
        if mode != HealthAdviceMode::AutoSafe {
            return outcome;
        }

        let state = match ibis_search::health::advice_state(db).await {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(
                    "[HEALTH] auto_safe state read failed: {}",
                    crate::health::safe_error(&error)
                );
                return outcome;
            }
        };
        let recent = match ibis_search::health::recent_advice(db, 8, 500).await {
            Ok(recent) => recent,
            Err(error) => {
                tracing::warn!(
                    "[HEALTH] auto_safe advice read failed: {}",
                    crate::health::safe_error(&error)
                );
                return outcome;
            }
        };
        let resolved_rules = rules::resolve(&cfg.health.advice);

        let mut candidates: Vec<HealthAdvice> = recent
            .into_iter()
            .filter(|advice| {
                matches!(
                    advice.status,
                    AdviceStatus::Open | AdviceStatus::Acknowledged
                ) && advice
                    .action
                    .as_ref()
                    .map(|action| action.kind.is_auto_safe())
                    .unwrap_or(false)
            })
            .collect();
        candidates.sort_by(|a, b| {
            action_priority(a)
                .cmp(&action_priority(b))
                .then_with(|| b.severity.cmp(&a.severity))
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.dedupe_key.cmp(&b.dedupe_key))
        });
        candidates.retain(|advice| !self.in_cooldown(&advice.dedupe_key));
        candidates.truncate(MAX_ACTIONS_PER_TICK);

        let ingest_applied_24h = match ingest_applied_last_24h(db).await {
            Ok(count) => count,
            Err(error) => {
                tracing::warn!(
                    "[HEALTH] auto_safe ingest cap read failed: {}",
                    crate::health::safe_error(&error)
                );
                u64::MAX
            }
        };

        let now = Utc::now();
        let mut ingest_started = false;
        for advice in candidates {
            let Some(rule) = rules::RULES.iter().find(|rule| rule.id == advice.rule) else {
                self.record_attempt(&advice.dedupe_key);
                outcome.reports.push(report_skip(
                    &advice,
                    HealthActionKind::Manual,
                    ActionReason::NotAutoSafe,
                ));
                continue;
            };
            let Some(resolved) = resolved_rules
                .iter()
                .find(|resolved| resolved.rule.id == advice.rule)
            else {
                self.record_attempt(&advice.dedupe_key);
                outcome.reports.push(report_skip(
                    &advice,
                    rule.action.kind,
                    ActionReason::RuleDisabled,
                ));
                continue;
            };
            let inputs = DecisionInputs {
                enabled: cfg.health.enabled,
                mode,
                // Re-read per candidate: a requeue applied earlier in this
                // tick removes the expired running lease, so the prunes that
                // follow must not keep deferring on a stale count.
                heavy_running: match running_task_count(db).await {
                    Ok(count) => count > 0.0,
                    Err(error) => {
                        tracing::warn!(
                            "[HEALTH] auto_safe heavy-task check failed: {}",
                            crate::health::safe_error(&error)
                        );
                        true
                    }
                },
                ingest_available: ingest.is_some(),
                ingest_allowed: cfg.health.advice.auto_ingest,
                ingest_daily_cap: cfg.health.advice.auto_ingest_max_per_day,
                ingest_applied_24h,
                ingest_started_this_tick: ingest_started,
            };
            let decision = decide(&advice, rule, resolved, &state, &inputs, now);
            let started = Instant::now();
            let (disposition, reason, execution) = match decision {
                ActionDecision::Skip(reason) => (ActionDisposition::Skipped, Some(reason), None),
                ActionDecision::Defer(reason) => (ActionDisposition::Deferred, Some(reason), None),
                ActionDecision::Ready => {
                    if cfg.health.advice.dry_run {
                        let planned = match planned_rows(db, cfg, advice_action_kind(&advice)).await
                        {
                            Ok(rows) => rows,
                            Err(error) => {
                                tracing::warn!(
                                    "[HEALTH] auto_safe plan failed: {}",
                                    crate::health::safe_error(&error)
                                );
                                0
                            }
                        };
                        let execution = Executed {
                            metric: audit_metric(&advice),
                            before: planned as f64,
                            after: planned as f64,
                            rows: planned,
                            verdict: OutcomeVerdict::Unknown,
                        };
                        (ActionDisposition::DryRun, None, Some(execution))
                    } else {
                        match tokio::time::timeout(
                            Duration::from_secs(ACTION_TIMEOUT_SECS),
                            execute_action(db, cfg, &advice, ingest),
                        )
                        .await
                        {
                            Ok(Ok(execution)) => match apply_audit(db, &advice, &execution).await {
                                Ok(true) => {
                                    if matches!(
                                        advice.action.as_ref().map(|action| action.kind),
                                        Some(HealthActionKind::IncrementalIngest)
                                    ) {
                                        ingest_started = true;
                                    }
                                    (ActionDisposition::Applied, None, Some(execution))
                                }
                                Ok(false) => (
                                    ActionDisposition::Skipped,
                                    Some(ActionReason::NotOpen),
                                    None,
                                ),
                                Err(error) => {
                                    tracing::warn!(
                                        "[HEALTH] auto_safe audit failed: {}",
                                        crate::health::safe_error(&error)
                                    );
                                    (
                                        ActionDisposition::Failed,
                                        Some(ActionReason::ApplyFailed),
                                        None,
                                    )
                                }
                            },
                            Ok(Err(reason)) => {
                                let disposition = match reason {
                                    ActionReason::HeavyRunning | ActionReason::OneRepoPerTick => {
                                        ActionDisposition::Deferred
                                    }
                                    ActionReason::NotDue
                                    | ActionReason::WorkspaceUnresolved
                                    | ActionReason::WorkspaceMissing
                                    | ActionReason::RepoUnresolved
                                    | ActionReason::IngestUnavailable => ActionDisposition::Skipped,
                                    _ => ActionDisposition::Failed,
                                };
                                (disposition, Some(reason), None)
                            }
                            Err(_) => {
                                (ActionDisposition::Failed, Some(ActionReason::Timeout), None)
                            }
                        }
                    }
                }
            };
            let report = build_report(&advice, disposition, reason, execution, started);
            if matches!(
                disposition,
                ActionDisposition::Skipped | ActionDisposition::Failed | ActionDisposition::DryRun
            ) {
                self.record_attempt(&advice.dedupe_key);
            }
            log_report(&report);
            outcome.reports.push(report);
        }
        outcome
    }

    fn in_cooldown(&self, dedupe_key: &str) -> bool {
        let attempts = self.last_attempt.lock().unwrap();
        attempts
            .get(dedupe_key)
            .map(|at| at.elapsed() < Duration::from_secs(ATTEMPT_COOLDOWN_SECS))
            .unwrap_or(false)
    }

    fn record_attempt(&self, dedupe_key: &str) {
        let mut attempts = self.last_attempt.lock().unwrap();
        let cooldown = Duration::from_secs(ATTEMPT_COOLDOWN_SECS);
        attempts.retain(|_, at| at.elapsed() < cooldown);
        attempts.insert(dedupe_key.to_string(), Instant::now());
    }
}

fn action_priority(advice: &HealthAdvice) -> u8 {
    match advice.action.as_ref().map(|action| action.kind) {
        Some(HealthActionKind::RequeueExpiredTasks) => 0,
        Some(HealthActionKind::PruneExpiredCaches) => 1,
        Some(HealthActionKind::PruneAccessLog) => 2,
        Some(HealthActionKind::PruneHealthSamples) => 3,
        Some(HealthActionKind::IncrementalIngest) => 4,
        _ => 5,
    }
}

/// One executed action, ready for the audit.
struct Executed {
    metric: MetricName,
    before: f64,
    after: f64,
    rows: u64,
    verdict: OutcomeVerdict,
}

async fn execute_action(
    db: &dyn Executor,
    cfg: &Config,
    advice: &HealthAdvice,
    ingest: Option<&dyn IngestSink>,
) -> Result<Executed, ActionReason> {
    match advice_action_kind(advice) {
        HealthActionKind::PruneExpiredCaches => {
            let outcome = db.execute(&cache_prune_sql(cfg)).await.map_err(|error| {
                tracing::warn!(
                    "[HEALTH] auto_safe cache prune failed: {}",
                    crate::health::safe_error(&error)
                );
                ActionReason::DbError
            })?;
            let rows = returned_rows(&outcome);
            Ok(Executed {
                metric: MetricName::HealthActionRows,
                before: rows as f64,
                after: 0.0,
                rows,
                verdict: verdict_for_rows(rows),
            })
        }
        HealthActionKind::PruneAccessLog => {
            let outcome = db
                .execute(&access_log_prune_sql(cfg))
                .await
                .map_err(|error| {
                    tracing::warn!(
                        "[HEALTH] auto_safe access-log prune failed: {}",
                        crate::health::safe_error(&error)
                    );
                    ActionReason::DbError
                })?;
            let rows = returned_rows(&outcome);
            Ok(Executed {
                metric: MetricName::HealthActionRows,
                before: rows as f64,
                after: 0.0,
                rows,
                verdict: verdict_for_rows(rows),
            })
        }
        HealthActionKind::PruneHealthSamples => {
            let outcome = db
                .execute(&health_samples_prune_sql(cfg))
                .await
                .map_err(|error| {
                    tracing::warn!(
                        "[HEALTH] auto_safe health prune failed: {}",
                        crate::health::safe_error(&error)
                    );
                    ActionReason::DbError
                })?;
            let rows = returned_rows(&outcome);
            Ok(Executed {
                metric: MetricName::HealthActionRows,
                before: rows as f64,
                after: 0.0,
                rows,
                verdict: verdict_for_rows(rows),
            })
        }
        HealthActionKind::RequeueExpiredTasks => {
            let max_recoveries = task_policy(cfg).max_recoveries();
            let mut vars = Vars::new();
            vars.insert(
                "max_recoveries".to_string(),
                Value::from_t(i64::from(max_recoveries)),
            );
            let outcome = db
                .smart_query(requeue_expired_sql(), vars)
                .await
                .map_err(|error| {
                    tracing::warn!(
                        "[HEALTH] auto_safe requeue failed: {}",
                        crate::health::safe_error(&error)
                    );
                    ActionReason::DbError
                })?;
            let rows = returned_rows(&outcome);
            if rows == 0 {
                // Nothing eligible: leave the advice open so the operator sees
                // a stuck queue that requeue cannot fix.
                return Err(ActionReason::NotDue);
            }
            Ok(Executed {
                metric: MetricName::HealthActionRows,
                before: rows as f64,
                after: 0.0,
                rows,
                verdict: verdict_for_rows(rows),
            })
        }
        HealthActionKind::IncrementalIngest => {
            let Some(ingest) = ingest else {
                return Err(ActionReason::IngestUnavailable);
            };
            let Some(project) = advice.project.as_deref().filter(|value| !value.is_empty()) else {
                return Err(ActionReason::WorkspaceUnresolved);
            };
            ingest.enqueue(project)?;
            let lag = advice
                .evidence
                .get(&MetricName::GitIngestLagCommits)
                .copied()
                .unwrap_or(0.0);
            Ok(Executed {
                metric: MetricName::GitIngestLagCommits,
                before: lag,
                after: lag,
                rows: 0,
                verdict: OutcomeVerdict::Unknown,
            })
        }
        HealthActionKind::Manual => Err(ActionReason::NotAutoSafe),
    }
}

async fn apply_audit(
    db: &dyn Executor,
    advice: &HealthAdvice,
    execution: &Executed,
) -> Result<bool, String> {
    let outcome = HealthOutcome {
        metric: execution.metric,
        before: execution.before,
        after: execution.after,
        // `advice::apply` recomputes the delta; keep the local value coherent.
        delta: execution.after - execution.before,
        verdict: execution.verdict,
        applied_by: Some(AUTO_SAFE_ACTOR.to_string()),
        // The +1/+7 day rollup owns the rule-metric verdict (T2.3).
        stage: None,
        measured_at: None,
    };
    advice::apply(db, &advice.dedupe_key, Some(outcome)).await
}

/// Planned rows for a dry-run: read-only counts with the same predicates as
/// the mutations.
async fn planned_rows(
    db: &dyn Executor,
    cfg: &Config,
    action: HealthActionKind,
) -> Result<u64, String> {
    match action {
        HealthActionKind::PruneExpiredCaches => {
            let embedding = count(
                db,
                &format!(
                    "SELECT count() AS value FROM embedding_cache WHERE created_at != NONE \
                     AND created_at < time::now() - {}s GROUP ALL;",
                    cfg.ai.embedding.disk_cache_ttl_secs.max(1)
                ),
                Vars::new(),
            )
            .await?;
            let response = count(
                db,
                &format!(
                    "SELECT count() AS value FROM llm_response_cache WHERE created_at != NONE \
                     AND created_at < time::now() - {}s GROUP ALL;",
                    cfg.ai.response_cache.ttl_secs.max(1)
                ),
                Vars::new(),
            )
            .await?;
            Ok((embedding + response).max(0.0) as u64)
        }
        HealthActionKind::PruneAccessLog => {
            let days = cfg
                .memory
                .dynamics
                .access_log
                .retention_days
                .clamp(1, 3_650);
            let value = count(
                db,
                &format!(
                    "SELECT count() AS value FROM memory_access WHERE accessed_at < \
                     time::now() - {days}d GROUP ALL;"
                ),
                Vars::new(),
            )
            .await?;
            Ok(value.max(0.0) as u64)
        }
        HealthActionKind::PruneHealthSamples => {
            let samples = count(
                db,
                &format!(
                    "SELECT count() AS value FROM metric_sample WHERE sampled_at < \
                     time::now() - {}d GROUP ALL;",
                    cfg.health.retention_days
                ),
                Vars::new(),
            )
            .await?;
            let snapshots = count(
                db,
                &format!(
                    "SELECT count() AS value FROM health_snapshot WHERE generated_at < \
                     time::now() - {}d GROUP ALL;",
                    cfg.health.snapshot_retention_days
                ),
                Vars::new(),
            )
            .await?;
            Ok((samples + snapshots).max(0.0) as u64)
        }
        HealthActionKind::RequeueExpiredTasks => {
            let mut vars = Vars::new();
            vars.insert(
                "max_recoveries".to_string(),
                Value::from_t(i64::from(task_policy(cfg).max_recoveries())),
            );
            let value = count(
                db,
                "SELECT count() AS value FROM task WHERE status = 'running' \
                 AND lease_expires_at != NONE AND lease_expires_at < time::now() \
                 AND recoveries < $max_recoveries AND cancel_requested = false GROUP ALL;",
                vars,
            )
            .await?;
            Ok(value.max(0.0) as u64)
        }
        HealthActionKind::IncrementalIngest => Ok(0),
        HealthActionKind::Manual => Ok(0),
    }
}

async fn count(db: &dyn Executor, sql: &str, vars: Vars) -> Result<f64, String> {
    let outcome = db
        .smart_query(sql, vars)
        .await
        .map_err(|error| error.to_string())?;
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&values)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "value")))
        .unwrap_or(0.0))
}

async fn running_task_count(db: &dyn Executor) -> Result<f64, String> {
    count(
        db,
        "SELECT count() AS value FROM task WHERE status = 'running' GROUP ALL;",
        Vars::new(),
    )
    .await
}

async fn ingest_applied_last_24h(db: &dyn Executor) -> Result<u64, String> {
    let value = count(
        db,
        "SELECT count() AS value FROM health_advice WHERE rule = 'stale_index' \
         AND status = 'applied' AND applied_at != NONE AND applied_at > time::now() - 24h \
         GROUP ALL;",
        Vars::new(),
    )
    .await?;
    Ok(value.max(0.0) as u64)
}

/// `DELETE` of expired cache rows, in one transaction. `RETURN BEFORE` is the
/// SurrealDB 4.0 contract for counting deleted rows (the existing cache stores
/// use the same form).
pub fn cache_prune_sql(cfg: &Config) -> String {
    format!(
        "BEGIN TRANSACTION;\n\
         DELETE embedding_cache WHERE created_at != NONE AND created_at < time::now() - {}s \
         RETURN BEFORE;\n\
         DELETE llm_response_cache WHERE created_at != NONE AND created_at < time::now() - {}s \
         RETURN BEFORE;\n\
         COMMIT TRANSACTION;",
        cfg.ai.embedding.disk_cache_ttl_secs.max(1),
        cfg.ai.response_cache.ttl_secs.max(1)
    )
}

/// `DELETE` of `memory_access` rows past the configured retention.
pub fn access_log_prune_sql(cfg: &Config) -> String {
    let days = cfg
        .memory
        .dynamics
        .access_log
        .retention_days
        .clamp(1, 3_650);
    format!("DELETE memory_access WHERE accessed_at < time::now() - {days}d RETURN BEFORE;")
}

/// `DELETE` of the health series past their configured retention.
pub fn health_samples_prune_sql(cfg: &Config) -> String {
    format!(
        "BEGIN TRANSACTION;\n\
         DELETE metric_sample WHERE sampled_at < time::now() - {}d RETURN BEFORE;\n\
         DELETE health_snapshot WHERE generated_at < time::now() - {}d RETURN BEFORE;\n\
         COMMIT TRANSACTION;",
        cfg.health.retention_days, cfg.health.snapshot_retention_days
    )
}

/// Requeue of expired `running` leases with budget left. Mirrors
/// `recovery_decision` plus the "never cancel_requested" guard; it never
/// cancels or fails a task.
pub fn requeue_expired_sql() -> &'static str {
    "UPDATE task SET status = 'queued', lease_owner = NONE, lease_expires_at = NONE, \
     recoveries = recoveries + 1, updated_at = time::now() \
     WHERE status = 'running' AND lease_expires_at != NONE \
     AND lease_expires_at < time::now() AND recoveries < $max_recoveries \
     AND cancel_requested = false RETURN BEFORE;"
}

/// Pure eligibility matrix shared with the SQL predicate. A task is eligible
/// only when it is running, its lease expired, it has budget left and no
/// cancellation was requested.
pub fn requeue_eligible(
    status: TaskStatus,
    lease_expired: bool,
    recoveries: u32,
    max_recoveries: u32,
    cancel_requested: bool,
) -> bool {
    !cancel_requested
        && recovery_decision(status, lease_expired, recoveries, max_recoveries)
            == RecoveryDecision::Requeue
}

fn task_policy(cfg: &Config) -> TaskPolicy {
    TaskPolicy::new(
        cfg.tasks.lease_secs,
        cfg.tasks.heartbeat_secs,
        cfg.tasks.max_recoveries,
        cfg.tasks.retention_days,
    )
}

fn returned_rows(outcome: &QueryOutcome) -> u64 {
    outcome
        .statements()
        .iter()
        .map(|value| match value {
            Value::Array(items) => items.len() as u64,
            Value::Object(_) => 1,
            _ => 0,
        })
        .sum()
}

fn verdict_for_rows(rows: u64) -> OutcomeVerdict {
    if rows > 0 {
        OutcomeVerdict::Improved
    } else {
        OutcomeVerdict::Unchanged
    }
}

fn audit_metric(advice: &HealthAdvice) -> MetricName {
    match advice.action.as_ref().map(|action| action.kind) {
        Some(HealthActionKind::RequeueExpiredTasks) => MetricName::HealthActionRows,
        Some(HealthActionKind::IncrementalIngest) => MetricName::GitIngestLagCommits,
        _ => MetricName::HealthActionRows,
    }
}

fn parse_ts(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

fn advice_action_kind(advice: &HealthAdvice) -> HealthActionKind {
    advice
        .action
        .as_ref()
        .map(|action| action.kind)
        .unwrap_or(HealthActionKind::Manual)
}

fn build_report(
    advice: &HealthAdvice,
    disposition: ActionDisposition,
    reason: Option<ActionReason>,
    execution: Option<Executed>,
    started: Instant,
) -> ActionReport {
    let execution = execution.unwrap_or(Executed {
        metric: audit_metric(advice),
        before: 0.0,
        after: 0.0,
        rows: 0,
        verdict: OutcomeVerdict::Unknown,
    });
    ActionReport {
        rule: advice.rule,
        action: advice_action_kind(advice),
        project: advice.project.clone(),
        dedupe_key: advice.dedupe_key.clone(),
        disposition,
        rows: execution.rows,
        before: execution.before,
        after: execution.after,
        verdict: execution.verdict,
        duration_ms: started.elapsed().as_millis() as u64,
        reason,
        partial: matches!(reason, Some(ActionReason::IngestUnavailable)),
    }
}

fn report_skip(
    advice: &HealthAdvice,
    action: HealthActionKind,
    reason: ActionReason,
) -> ActionReport {
    ActionReport {
        rule: advice.rule,
        action,
        project: advice.project.clone(),
        dedupe_key: advice.dedupe_key.clone(),
        disposition: ActionDisposition::Skipped,
        rows: 0,
        before: 0.0,
        after: 0.0,
        verdict: OutcomeVerdict::Unknown,
        duration_ms: 0,
        reason: Some(reason),
        partial: false,
    }
}

fn log_report(report: &ActionReport) {
    // One content-free line per attempt: closed rule/action/outcome/reason
    // enums, a numeric duration/row count and the known project key. No
    // message, query, memory content or path.
    let project = report.project.as_deref().unwrap_or("");
    let reason = report.reason.map(ActionReason::as_str).unwrap_or("");
    if report.disposition == ActionDisposition::Deferred {
        tracing::debug!(
            target: "health",
            rule = report.rule.as_str(),
            action = report.action.as_str(),
            outcome = report.disposition.as_str(),
            duration_ms = report.duration_ms,
            rows = report.rows,
            project,
            reason,
            partial = report.partial,
            "health_action"
        );
    } else {
        tracing::info!(
            target: "health",
            rule = report.rule.as_str(),
            action = report.action.as_str(),
            outcome = report.disposition.as_str(),
            duration_ms = report.duration_ms,
            rows = report.rows,
            project,
            reason,
            partial = report.partial,
            "health_action"
        );
    }
}

#[cfg(test)]
mod tests;
