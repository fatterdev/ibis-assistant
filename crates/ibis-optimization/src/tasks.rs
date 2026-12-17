//! E16 — pure task-store model and SQL builders.
//!
//! A durable `task` row is the envelope of a long pass: lease/fencing,
//! checkpoint and recovery decisions live here as pure functions, so the
//! runner (`ibis-server`) only binds values and executes statements. Nothing
//! in this module touches the database; the live UNIQUE/NONE probe lives in
//! `crates/ibis-db/tests/live_surreal.rs`.

use ibis_db::ids::is_safe_record_id;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use surrealdb::types::SurrealValue;

use crate::observations::ObservationPassReport;

/// The consolidation task kind (E16 v1). Kinds are a Rust whitelist (not a DB
/// union) so adding one does not require a `REMOVE`/`DEFINE` cycle.
pub const TASK_KIND_MEMORY_CONSOLIDATE: &str = "memory_consolidate";

/// WQ-8 S6: a delegated agent run on a repository. Checkpoint = backend +
/// session/thread id + turn (contracts §7).
pub const TASK_KIND_AGENT_RUN: &str = "agent_run";

/// WQ-9 T2.4: the reflection task the surprise/momentum gate enqueues. Its
/// execution (priority, `SURPRISE:`/`INVARIANT:` prompt, lease) is T2.5.
pub const TASK_KIND_MEMORY_REFLECT: &str = "memory_reflect";

/// WQ-9 T3.5: the daily decay sweep. One task per store (`system` project),
/// executed by the daemon-owned maintenance loop under the E16 lease.
pub const TASK_KIND_DECAY_SWEEP: &str = "decay_sweep";

/// Error prefix the agent-run pass uses for a cooperative cancellation. The
/// runner maps it to [`TaskRunOutcome::Cancelled`] instead of `Failed`.
pub const TASK_CANCELLED_PREFIX: &str = "cancelled:";

/// Canonical cancellation marker kept in `task.error`. WQ-8 R6 makes
/// `cancelled` a native `task_status` value, so this string is no longer the
/// status encoding — it is the reason/back-compat marker: rows written before
/// R6 (terminal `failed` + this marker) still project as cancelled.
pub const TASK_CANCELLED_ERROR: &str = "cancelled";

/// Shipped policy defaults (mirror `ibis_core::config::TasksConfig`).
pub const DEFAULT_LEASE_SECS: u64 = 30;
pub const DEFAULT_HEARTBEAT_SECS: u64 = 10;
pub const DEFAULT_MAX_RECOVERIES: u32 = 3;
pub const DEFAULT_RETENTION_DAYS: u64 = 30;

/// Clamp bounds from the E16 contract (§4.7).
pub const LEASE_SECS_MIN: u64 = 10;
pub const LEASE_SECS_MAX: u64 = 600;
pub const MAX_RECOVERIES_MIN: u32 = 1;
pub const MAX_RECOVERIES_MAX: u32 = 10;
pub const RETENTION_DAYS_MIN: u64 = 1;
pub const RETENTION_DAYS_MAX: u64 = 365;

/// Validation failures for task identifiers and active keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskModelError {
    EmptyKind,
    EmptyProject,
    EmptyTaskId,
    EmptySubject,
    UnsafeRecordId,
    NonTerminalFinish,
}

impl std::fmt::Display for TaskModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TaskModelError::EmptyKind => write!(f, "task kind must not be empty"),
            TaskModelError::EmptyProject => write!(f, "task project must not be empty"),
            TaskModelError::EmptyTaskId => write!(f, "task id must not be empty"),
            TaskModelError::EmptySubject => write!(f, "task decision subject must not be empty"),
            TaskModelError::UnsafeRecordId => write!(f, "task id is not a safe record id"),
            TaskModelError::NonTerminalFinish => {
                write!(f, "finish status must be completed or failed")
            }
        }
    }
}

impl std::error::Error for TaskModelError {}

/// Clamped runtime policy derived from `tasks.*` (`ibis_core::config`).
/// Fields are private so every construction goes through [`TaskPolicy::new`]
/// (or [`TaskPolicy::default`]) and cannot bypass the clamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskPolicy {
    lease_secs: u64,
    heartbeat_secs: u64,
    max_recoveries: u32,
    retention_days: u64,
}

impl Default for TaskPolicy {
    fn default() -> Self {
        TaskPolicy {
            lease_secs: DEFAULT_LEASE_SECS,
            heartbeat_secs: DEFAULT_HEARTBEAT_SECS,
            max_recoveries: DEFAULT_MAX_RECOVERIES,
            retention_days: DEFAULT_RETENTION_DAYS,
        }
    }
}

impl TaskPolicy {
    /// Applies the documented clamps: lease `[10, 600]`, heartbeat
    /// `[1, lease/2]`, recoveries `[1, 10]`, retention `[1, 365]`.
    pub fn new(
        lease_secs: u64,
        heartbeat_secs: u64,
        max_recoveries: u32,
        retention_days: u64,
    ) -> Self {
        let lease_secs = lease_secs.clamp(LEASE_SECS_MIN, LEASE_SECS_MAX);
        let heartbeat_secs = heartbeat_secs.clamp(1, (lease_secs / 2).max(1));
        TaskPolicy {
            lease_secs,
            heartbeat_secs,
            max_recoveries: max_recoveries.clamp(MAX_RECOVERIES_MIN, MAX_RECOVERIES_MAX),
            retention_days: retention_days.clamp(RETENTION_DAYS_MIN, RETENTION_DAYS_MAX),
        }
    }

    /// Duration literal interpolated into claim/heartbeat SQL (an integer,
    /// never user content).
    pub fn lease_literal(&self) -> String {
        format!("{}s", self.lease_secs)
    }

    /// Retention literal interpolated into the prune SQL.
    pub fn retention_literal(&self) -> String {
        format!("{}d", self.retention_days)
    }

    pub fn lease_secs(&self) -> u64 {
        self.lease_secs
    }

    pub fn heartbeat_secs(&self) -> u64 {
        self.heartbeat_secs
    }

    pub fn max_recoveries(&self) -> u32 {
        self.max_recoveries
    }

    pub fn retention_days(&self) -> u64 {
        self.retention_days
    }
}

/// Task lifecycle states, mirroring the `task_status` DB type (WQ-8 R6 adds
/// the native `cancelled` terminal state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Queued,
    Running,
    Completed,
    Cancelled,
    Failed,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Queued => "queued",
            TaskStatus::Running => "running",
            TaskStatus::Completed => "completed",
            TaskStatus::Cancelled => "cancelled",
            TaskStatus::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(TaskStatus::Queued),
            "running" => Some(TaskStatus::Running),
            "completed" => Some(TaskStatus::Completed),
            "cancelled" => Some(TaskStatus::Cancelled),
            "failed" => Some(TaskStatus::Failed),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskStatus::Completed | TaskStatus::Cancelled | TaskStatus::Failed
        )
    }

    /// Terminal states are immutable; `running` may requeue on shutdown or
    /// recovery, finish as either terminal state, or be cancelled by an
    /// operator. `queued` may also be cancelled before it ever runs.
    pub fn can_transition_to(self, next: TaskStatus) -> bool {
        match self {
            TaskStatus::Queued => matches!(next, TaskStatus::Running | TaskStatus::Cancelled),
            TaskStatus::Running => matches!(
                next,
                TaskStatus::Queued
                    | TaskStatus::Completed
                    | TaskStatus::Cancelled
                    | TaskStatus::Failed
            ),
            TaskStatus::Completed | TaskStatus::Cancelled | TaskStatus::Failed => false,
        }
    }
}

/// What boot recovery should do with a task row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecision {
    Requeue,
    Fail,
    Skip,
}

/// Pure recovery matrix (§4.2/§4.4): only an expired `running` lease is
/// actionable; terminal and queued rows are skipped, and the recovery budget
/// decides between requeue and terminal failure.
pub fn recovery_decision(
    status: TaskStatus,
    lease_expired: bool,
    recoveries: u32,
    max_recoveries: u32,
) -> RecoveryDecision {
    if status != TaskStatus::Running || !lease_expired {
        return RecoveryDecision::Skip;
    }
    if recoveries < max_recoveries {
        RecoveryDecision::Requeue
    } else {
        RecoveryDecision::Fail
    }
}

/// Checkpoint persisted on the task row: observability plus the budget ledger,
/// never the source of truth for resuming (the backlog is).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, SurrealValue)]
pub struct TaskCheckpoint {
    pub last_item_id: Option<String>,
    pub items_done: u64,
    pub items_total: u64,
    pub summaries_used: u64,
    pub scopes_done: u64,
    pub scopes_total: u64,
    /// WQ-8 S6: delegated-run checkpoint (`None` for consolidation tasks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub agent: Option<AgentCheckpoint>,
}

impl TaskCheckpoint {
    /// Always returns the complete object, including fields not yet known
    /// (`last_item_id: null`, counters at zero). The agent section is omitted
    /// for consolidation tasks so the memory shape stays stable.
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "last_item_id": self.last_item_id,
            "items_done": self.items_done,
            "items_total": self.items_total,
            "summaries_used": self.summaries_used,
            "scopes_done": self.scopes_done,
            "scopes_total": self.scopes_total,
        });
        if let Some(agent) = &self.agent {
            value["agent"] = json!(agent);
        }
        value
    }
}

/// Vendor-reported usage accumulated by one delegated run. Never estimated:
/// `None` means the vendor exposed no usage for that turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, SurrealValue)]
#[serde(default)]
pub struct AgentUsageRecord {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Vendor quota window, verbatim (empty when unknown).
    pub quota: String,
    pub detail: String,
}

impl AgentUsageRecord {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Saturating accumulation of one turn's vendor report.
    pub fn merge(&mut self, other: &AgentUsageRecord) {
        self.requests = self.requests.saturating_add(other.requests);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        if !other.quota.is_empty() {
            self.quota = other.quota.clone();
        }
        if !other.detail.is_empty() {
            self.detail = other.detail.clone();
        }
    }
}

/// WQ-8 S6 checkpoint: `{backend, session_id, turn}` plus the vendor usage and
/// a bounded observability tail.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, SurrealValue)]
#[serde(default)]
pub struct AgentCheckpoint {
    pub backend: String,
    pub session_id: String,
    pub turn: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub usage: Option<AgentUsageRecord>,
    /// Human-readable tool summary (bounded; last [`AGENT_TOOL_EVENTS_KEPT`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[surreal(default)]
    pub tool_events: Vec<String>,
    /// Bounded tail of the final text (observability, never the source of
    /// truth for the caller's answer).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[surreal(default)]
    pub last_text: String,
    /// True once a cancel was observed by the run loop.
    pub cancelled: bool,
}

/// Upper bound on tool-event strings persisted per checkpoint.
pub const AGENT_TOOL_EVENTS_KEPT: usize = 20;

/// WQ-8 S6 `agent_run` parameters (contracts §7 / spec §4.4). Everything the
/// run needs to resume is snapshotted here, never read from the live config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, SurrealValue)]
#[serde(default)]
pub struct AgentRunParams {
    pub backend: String,
    pub model: String,
    pub prompt: String,
    /// Working directory the agent runs in (canonical path when available).
    pub cwd: String,
    /// Repository the run targets (informational; `cwd` is authoritative).
    pub repository: String,
    /// `deny_all | read_only | ask | allow`.
    pub permission: String,
    /// pi has no approval gate: it is rejected unless this is true.
    pub sandbox: bool,
    pub max_turns: u32,
    pub timeout_secs: u64,
    /// Optional vendor-token budget (pre/post turn checks, never invented).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub budget_tokens: Option<u64>,
    /// Resume from a vendor session/thread id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub fork_from: Option<String>,
}

/// Snapshot of the parameters a task was born with. The resume must use these
/// values, not the live config (E16 §4.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SurrealValue)]
pub struct TaskParams {
    pub max_items: u64,
    pub max_llm_summaries: u64,
    pub mode: String,
    /// WQ-8 S6: present only on `agent_run` tasks. Defaulted so pre-S6 rows
    /// keep decoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub agent: Option<AgentRunParams>,
    /// WQ-9 T2.5: the cluster momentum at enqueue time, used to prioritize
    /// queued `memory_reflect` tasks (`momentum_acc DESC, created_at ASC`).
    /// Defaulted so pre-T2.5 rows keep decoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub momentum_acc: Option<f64>,
    /// WQ-9 T2.4: the `memory_cluster` a `memory_reflect` task reasons about.
    /// Defaulted so pre-T2.4 rows keep decoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub cluster_id: Option<String>,
    /// WQ-9 T2.4: the slow invariant the top-down comparison matched (the
    /// consolidator verifies a violation or updates the invariant in T2.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub invariant_id: Option<String>,
    /// F6: the explicit merge floor this pass must resume with. `None` keeps
    /// the daemon-loop behavior (`Optimizer::dup_similarity_min`, default
    /// 0.80); `Some(0.90)` is the safe bar the `memory_consolidate` tool
    /// snapshots for an explicit/automation pass. Defaulted so pre-F6 task
    /// rows keep decoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub similarity_min: Option<f64>,
    /// WQ-13 B5: the subject of an identity continuation decision (the
    /// normalized new remote, or the label when the sighting has no remote).
    /// Additive and defaulted so pre-B5 rows keep decoding; a cluster
    /// `memory_reflect` task omits it (`skip_serializing_if`), so the cluster
    /// envelope is byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub decision_subject: Option<String>,
    /// WQ-13 B5: why the engine abstained (the tension reason plus policy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub decision_reason: Option<String>,
    /// WQ-13 B5: the abstention policy (`task` / `ask`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub decision_policy: Option<String>,
    /// WQ-13 B5: the JSON brief (evidence, tension, invariants, candidate,
    /// remote, label, folder) and, after resolution, the recorded outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[surreal(default)]
    pub decision_evidence: Option<String>,
}

/// Observer seam for a long pass: `consolidate_loop` and `observations_pass`
/// call it at item/scope boundaries. Implementations must be cheap and
/// non-blocking (the server impl buffers DB writes in a writer task).
pub trait PassCheckpoint: Send + Sync {
    /// false = lease lost or shutdown: the pass stops at the next item boundary.
    fn should_continue(&self) -> bool;
    /// After an item was persisted (`ok` | `noise` | `error`).
    fn item_done(&self, item_id: &str, outcome: &str, items_total: usize);
    /// `items_total` is known right after the backlog select; default no-op.
    fn items_total(&self, _total: usize) {}
    /// After reconcile + synthesis of one scope.
    fn scope_done(&self, report: &ObservationPassReport);
    /// Remaining synthesis budget (`None` = use the config cap).
    fn remaining_summaries(&self) -> Option<usize>;
    /// WQ-8 S6: persisted delegated-run checkpoint (`None` = fresh run).
    fn agent_checkpoint(&self) -> Option<AgentCheckpoint> {
        None
    }
    /// WQ-8 S6: publish a delegated-run checkpoint (default no-op).
    fn agent_progress(&self, _checkpoint: AgentCheckpoint) {}
}

/// Remaining synthesis budget for a task: `cap - used`, saturating at zero.
pub fn remaining_summaries(cap: usize, used: usize) -> usize {
    cap.saturating_sub(used)
}

/// A fresh 32-hex task id (UUID v4, simple form).
pub fn new_task_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Renders and validates `task:⟨<32 hex>⟩`; the id is interpolated into SQL
/// only after `is_safe_record_id` accepts it.
pub fn task_record_id(task_id: &str) -> Result<String, TaskModelError> {
    let id = task_id.trim();
    if id.is_empty() {
        return Err(TaskModelError::EmptyTaskId);
    }
    // Accept the plain key, the full `task:<key>` form and the guillemet
    // rendering returned by `record_id_to_plain`/the driver.
    let key = id.strip_prefix("task:").unwrap_or(id);
    let key = key.trim_matches(|c| c == '\u{27e8}' || c == '\u{27e9}');
    if key.len() != 32 || !key.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(TaskModelError::UnsafeRecordId);
    }
    let record = ibis_db::ids::format_record_id("task", key);
    if !is_safe_record_id(&record) {
        return Err(TaskModelError::UnsafeRecordId);
    }
    Ok(record)
}

/// `"{kind}:{project_lower}"`, the UNIQUE guard for active tasks. Empty or
/// whitespace-only inputs are rejected.
pub fn active_key(kind: &str, project: &str) -> Result<String, TaskModelError> {
    let kind = kind.trim();
    if kind.is_empty() {
        return Err(TaskModelError::EmptyKind);
    }
    let project = project.trim().to_lowercase();
    if project.is_empty() {
        return Err(TaskModelError::EmptyProject);
    }
    Ok(format!("{kind}:{project}"))
}

/// `CREATE` statement for a queued task. `$kind`, `$project`, `$params`,
/// `$active_key` and `$actor` are bound by the caller.
pub fn create_task_sql(task_id: &str) -> Result<String, TaskModelError> {
    let id = task_record_id(task_id)?;
    Ok(format!(
        "CREATE {id} SET kind = $kind, status = 'queued', project = $project, \
         params = $params, active_key = $active_key, requested_by = $actor;"
    ))
}

/// Atomic claim: one statement, the winner is whoever gets rows back. WQ-8 A5:
/// an expired lease whose cancellation was already requested is never
/// re-claimed — boot recovery terminates it instead.
pub fn claim_task_sql(task_id: &str, policy: &TaskPolicy) -> Result<String, TaskModelError> {
    let id = task_record_id(task_id)?;
    let lease_secs = policy.lease_secs;
    Ok(format!(
        "UPDATE {id} SET status = 'running', lease_owner = $owner, \
         lease_epoch = lease_epoch + 1, lease_expires_at = time::now() + {lease_secs}s, \
         claims = claims + 1, claimed_at = time::now(), updated_at = time::now() \
         WHERE status = 'queued' OR (status = 'running' AND lease_expires_at < time::now() \
         AND cancel_requested = false) \
         RETURN AFTER;"
    ))
}

/// Heartbeat with fencing on owner + epoch; zero rows means the lease was lost.
pub fn heartbeat_task_sql(task_id: &str, policy: &TaskPolicy) -> Result<String, TaskModelError> {
    let id = task_record_id(task_id)?;
    let lease_secs = policy.lease_secs;
    Ok(format!(
        "UPDATE {id} SET lease_expires_at = time::now() + {lease_secs}s, \
         updated_at = time::now() \
         WHERE lease_owner = $owner AND lease_epoch = $epoch AND status = 'running' \
         RETURN AFTER;"
    ))
}

/// Checkpoint write with the same fencing; `$checkpoint` is the object from
/// [`TaskCheckpoint::to_json`].
pub fn checkpoint_task_sql(task_id: &str) -> Result<String, TaskModelError> {
    let id = task_record_id(task_id)?;
    Ok(format!(
        "UPDATE {id} SET checkpoint = $checkpoint, updated_at = time::now() \
         WHERE lease_owner = $owner AND lease_epoch = $epoch AND status = 'running' \
         RETURN AFTER;"
    ))
}

/// Terminal finish; clears `active_key` so the UNIQUE slot is released. The
/// terminal state is a validated enum, not a free string: `queued`/`running`
/// are rejected before any SQL is built.
pub fn finish_task_sql(task_id: &str, terminal: TaskStatus) -> Result<String, TaskModelError> {
    if !terminal.is_terminal() {
        return Err(TaskModelError::NonTerminalFinish);
    }
    let id = task_record_id(task_id)?;
    let terminal = terminal.as_str();
    Ok(format!(
        "UPDATE {id} SET status = '{terminal}', finished_at = time::now(), \
         updated_at = time::now(), active_key = NONE, error = $error, \
         checkpoint = $checkpoint \
         WHERE lease_owner = $owner AND lease_epoch = $epoch AND status = 'running' \
         RETURN AFTER;"
    ))
}

/// Clean shutdown requeue: keeps `active_key`, consumes no recovery.
pub fn requeue_task_sql(task_id: &str) -> Result<String, TaskModelError> {
    let id = task_record_id(task_id)?;
    Ok(format!(
        "UPDATE {id} SET status = 'queued', lease_owner = NONE, \
         lease_expires_at = NONE, updated_at = time::now() \
         WHERE lease_owner = $owner AND lease_epoch = $epoch AND status = 'running' \
         RETURN AFTER;"
    ))
}

/// Cancel a task that has not been claimed yet (S6 `tasks/cancel`). WQ-8 R6:
/// the row goes straight to the native terminal `cancelled` status. The
/// canonical `cancelled` marker stays in `error` so pre-R6 readers (and
/// operator output) keep the same explanation.
pub fn cancel_queued_task_sql(task_id: &str) -> Result<String, TaskModelError> {
    let id = task_record_id(task_id)?;
    Ok(format!(
        "UPDATE {id} SET status = 'cancelled', error = '{TASK_CANCELLED_ERROR}', \
         finished_at = time::now(), updated_at = time::now(), active_key = NONE \
         WHERE status = 'queued' RETURN AFTER;"
    ))
}

/// WQ-8 A5: cross-process cancel fence. A process that does not own the live
/// session only raises the durable flag; the owner reads it back from its
/// heartbeat/checkpoint and aborts the pass. Zero rows means the row is not
/// running (queued, terminal or unknown), so the caller falls back to the
/// queued cancel or reports the terminal state.
pub fn request_cancel_task_sql(task_id: &str) -> Result<String, TaskModelError> {
    let id = task_record_id(task_id)?;
    Ok(format!(
        "UPDATE {id} SET cancel_requested = true, updated_at = time::now() \
         WHERE status = 'running' RETURN AFTER;"
    ))
}

/// Boot recovery: expired leases with budget left return to the queue.
pub fn recovery_requeue_sql() -> &'static str {
    "UPDATE task SET status = 'queued', lease_owner = NONE, lease_expires_at = NONE, \
     recoveries = recoveries + 1, updated_at = time::now() \
     WHERE status = 'running' AND lease_expires_at < time::now() \
     AND recoveries < $max_recoveries;"
}

/// Boot recovery: expired leases out of budget fail and release the slot.
pub fn recovery_fail_sql() -> &'static str {
    "UPDATE task SET status = 'failed', error = 'lease_expired', finished_at = time::now(), \
     active_key = NONE, recoveries = recoveries + 1, updated_at = time::now() \
     WHERE status = 'running' AND lease_expires_at < time::now() \
     AND recoveries >= $max_recoveries;"
}

/// WQ-8 A5 boot recovery: a cancel requested while the owner was alive, but
/// whose lease has since expired, must not be resurrected by the requeue pass.
/// Runs first, so the terminal `cancelled` state wins over recovery.
pub fn recovery_cancel_sql() -> &'static str {
    "UPDATE task SET status = 'cancelled', error = 'cancelled', finished_at = time::now(), \
     active_key = NONE, updated_at = time::now() \
     WHERE status = 'running' AND cancel_requested = true AND lease_expires_at < time::now();"
}

/// Prune of terminal tasks past retention. `RETURN BEFORE` is the 4.0 contract
/// (DELETE … RETURN AFTER renders NONE); the caller logs the returned length.
pub fn prune_task_sql(retention_days: u64) -> String {
    let days = retention_days.clamp(RETENTION_DAYS_MIN, RETENTION_DAYS_MAX);
    format!(
        "DELETE task WHERE status IN ['completed', 'cancelled', 'failed'] \
         AND finished_at < time::now() - {days}d RETURN BEFORE;"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn active_key_is_normalized() {
        assert_eq!(
            active_key(TASK_KIND_MEMORY_CONSOLIDATE, " App ").unwrap(),
            "memory_consolidate:app"
        );
        assert_eq!(
            active_key(TASK_KIND_MEMORY_CONSOLIDATE, "MiXeD").unwrap(),
            "memory_consolidate:mixed"
        );
        assert_eq!(
            active_key(TASK_KIND_MEMORY_CONSOLIDATE, "  "),
            Err(TaskModelError::EmptyProject)
        );
        assert_eq!(active_key("  ", "app"), Err(TaskModelError::EmptyKind));
    }

    #[test]
    fn task_id_is_32_hex() {
        let id = new_task_id();
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        let record = task_record_id(&id).unwrap();
        assert_eq!(record, format!("task:\u{27e8}{id}\u{27e9}"));
        assert_eq!(
            task_record_id(&format!("task:{id}")).unwrap(),
            record,
            "full record-id form is accepted and normalized"
        );
        assert!(is_safe_record_id(&record));
        assert_eq!(task_record_id("  "), Err(TaskModelError::EmptyTaskId));
        // Short/unsafe ids never reach SQL interpolation.
        assert_eq!(task_record_id("abc"), Err(TaskModelError::UnsafeRecordId));
        assert_eq!(
            task_record_id("0123456789abcdef0123456789abcde;"),
            Err(TaskModelError::UnsafeRecordId)
        );
    }

    #[test]
    fn claim_sql_shape() {
        let sql = claim_task_sql(ID, &TaskPolicy::default()).unwrap();
        assert!(sql.contains("status = 'queued'"));
        assert!(sql.contains("lease_expires_at < time::now()"));
        assert!(sql.contains("lease_epoch = lease_epoch + 1"));
        assert!(sql.contains("RETURN AFTER"));
        assert!(sql.contains("30s"));
        // A5: an expired lease with a pending cancel is never re-claimed.
        assert!(sql.contains("cancel_requested = false"));
    }

    #[test]
    fn heartbeat_sql_shape() {
        let sql = heartbeat_task_sql(ID, &TaskPolicy::default()).unwrap();
        assert!(sql.contains("lease_owner = $owner"));
        assert!(sql.contains("lease_epoch = $epoch"));
        assert!(sql.contains("status = 'running'"));
        assert!(sql.contains("30s"));
    }

    #[test]
    fn finish_sql_clears_active_key() {
        let sql = finish_task_sql(ID, TaskStatus::Completed).unwrap();
        assert!(sql.contains("active_key = NONE"));
        assert!(sql.contains("finished_at = time::now()"));
        assert!(sql.contains("error = $error"));
        assert!(sql.contains("status = 'completed'"));
        // WQ-8 R6: cancelled is a native terminal state the owner can finish.
        let cancelled = finish_task_sql(ID, TaskStatus::Cancelled).unwrap();
        assert!(cancelled.contains("status = 'cancelled'"));
        assert!(cancelled.contains("active_key = NONE"));
        assert_eq!(
            finish_task_sql(ID, TaskStatus::Queued),
            Err(TaskModelError::NonTerminalFinish)
        );
        assert_eq!(
            finish_task_sql(ID, TaskStatus::Running),
            Err(TaskModelError::NonTerminalFinish)
        );
    }

    #[test]
    fn recovery_and_prune_sql_shape() {
        let requeue = recovery_requeue_sql();
        assert!(requeue.contains("status = 'queued'"));
        assert!(requeue.contains("recoveries = recoveries + 1"));
        assert!(requeue.contains("$max_recoveries"));
        let fail = recovery_fail_sql();
        assert!(fail.contains("status = 'failed'"));
        assert!(fail.contains("active_key = NONE"));
        assert!(fail.contains("$max_recoveries"));

        // A5: a pending cancel whose owner died must end terminal, not requeue.
        let cancel = recovery_cancel_sql();
        assert!(cancel.contains("status = 'cancelled'"));
        assert!(cancel.contains("cancel_requested = true"));
        assert!(cancel.contains("lease_expires_at < time::now()"));
        assert!(cancel.contains("active_key = NONE"));

        let prune = prune_task_sql(30);
        assert!(prune.contains("status IN ['completed', 'cancelled', 'failed']"));
        assert!(prune.contains("30d"));
        assert!(prune.contains("RETURN BEFORE"));
    }

    #[test]
    fn recovery_matrix() {
        // Expired running lease with budget left → requeue.
        assert_eq!(
            recovery_decision(TaskStatus::Running, true, 0, 3),
            RecoveryDecision::Requeue
        );
        // Expired running lease out of budget → failed.
        assert_eq!(
            recovery_decision(TaskStatus::Running, true, 3, 3),
            RecoveryDecision::Fail
        );
        // Live lease → nothing to do.
        assert_eq!(
            recovery_decision(TaskStatus::Running, false, 0, 3),
            RecoveryDecision::Skip
        );
        // Queued and terminal rows are never recovered.
        assert_eq!(
            recovery_decision(TaskStatus::Queued, true, 0, 3),
            RecoveryDecision::Skip
        );
        assert_eq!(
            recovery_decision(TaskStatus::Completed, true, 0, 3),
            RecoveryDecision::Skip
        );
        assert_eq!(
            recovery_decision(TaskStatus::Cancelled, true, 0, 3),
            RecoveryDecision::Skip
        );
        assert_eq!(
            recovery_decision(TaskStatus::Failed, true, 0, 3),
            RecoveryDecision::Skip
        );
    }

    #[test]
    fn terminal_states_are_immutable() {
        let all = [
            TaskStatus::Queued,
            TaskStatus::Running,
            TaskStatus::Completed,
            TaskStatus::Cancelled,
            TaskStatus::Failed,
        ];
        for terminal in [
            TaskStatus::Completed,
            TaskStatus::Cancelled,
            TaskStatus::Failed,
        ] {
            assert!(terminal.is_terminal());
            for next in all {
                assert!(
                    !terminal.can_transition_to(next),
                    "{terminal:?} must not transition to {next:?}"
                );
            }
        }
        assert!(TaskStatus::Queued.can_transition_to(TaskStatus::Running));
        assert!(TaskStatus::Queued.can_transition_to(TaskStatus::Cancelled));
        assert!(!TaskStatus::Queued.can_transition_to(TaskStatus::Completed));
        assert!(TaskStatus::Running.can_transition_to(TaskStatus::Completed));
        assert!(TaskStatus::Running.can_transition_to(TaskStatus::Cancelled));
        assert!(TaskStatus::Running.can_transition_to(TaskStatus::Failed));
        assert!(TaskStatus::Running.can_transition_to(TaskStatus::Queued));
    }

    /// WQ-8 R6: the Rust enum and the DB `task_status` union agree on every
    /// value (the migration and the DDL carry the same list).
    #[test]
    fn status_strings_round_trip() {
        for status in [
            TaskStatus::Queued,
            TaskStatus::Running,
            TaskStatus::Completed,
            TaskStatus::Cancelled,
            TaskStatus::Failed,
        ] {
            assert_eq!(TaskStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(TaskStatus::parse("bogus"), None);
        let ddl = ibis_db::schema::INIT_STATEMENTS
            .iter()
            .find(|statement| statement.contains("DEFINE TYPE IF NOT EXISTS task_status"))
            .expect("task_status DDL");
        for status in [
            TaskStatus::Queued,
            TaskStatus::Running,
            TaskStatus::Completed,
            TaskStatus::Cancelled,
            TaskStatus::Failed,
        ] {
            assert!(
                ddl.contains(&format!("'{}'", status.as_str())),
                "{ddl} is missing {}",
                status.as_str()
            );
        }
    }

    #[test]
    fn remaining_summaries_saturates() {
        assert_eq!(remaining_summaries(10, 10), 0);
        assert_eq!(remaining_summaries(10, 3), 7);
        assert_eq!(remaining_summaries(0, 5), 0);
        assert_eq!(remaining_summaries(10, 0), 10);
    }

    #[test]
    fn checkpoint_defaults() {
        let checkpoint = TaskCheckpoint::default();
        let value = checkpoint.to_json();
        assert_eq!(value["last_item_id"], Value::Null);
        assert_eq!(value["items_done"], 0);
        assert_eq!(value["items_total"], 0);
        assert_eq!(value["summaries_used"], 0);
        assert_eq!(value["scopes_done"], 0);
        assert_eq!(value["scopes_total"], 0);
        assert_eq!(value.as_object().map(|o| o.len()), Some(6));
    }

    #[test]
    fn agent_checkpoint_is_part_of_the_task_row_shape() {
        let mut checkpoint = TaskCheckpoint {
            agent: Some(AgentCheckpoint {
                backend: "opencode".into(),
                session_id: "ses-1".into(),
                turn: 3,
                usage: Some(AgentUsageRecord {
                    requests: 2,
                    input_tokens: 10,
                    output_tokens: 20,
                    quota: "free tier".into(),
                    detail: "vendor-reported".into(),
                }),
                tool_events: vec!["read(src/lib.rs)".into()],
                last_text: "done".into(),
                cancelled: false,
            }),
            ..Default::default()
        };
        let value = checkpoint.to_json();
        assert_eq!(value["agent"]["backend"], "opencode");
        assert_eq!(value["agent"]["session_id"], "ses-1");
        assert_eq!(value["agent"]["turn"], 3);
        assert_eq!(value["agent"]["usage"]["input_tokens"], 10);
        assert_eq!(value["agent"]["usage"]["output_tokens"], 20);
        assert_eq!(value["agent"]["tool_events"][0], "read(src/lib.rs)");
        // Memory counters keep their stable shape.
        assert_eq!(value["items_done"], 0);

        checkpoint.agent = None;
        assert_eq!(
            checkpoint.to_json().as_object().map(|o| o.len()),
            Some(6),
            "consolidation rows must not grow an agent section"
        );
    }

    #[test]
    fn agent_usage_accumulates_saturating() {
        let mut usage = AgentUsageRecord {
            requests: 1,
            input_tokens: 10,
            output_tokens: 5,
            quota: "".into(),
            detail: "".into(),
        };
        usage.merge(&AgentUsageRecord {
            requests: 2,
            input_tokens: 3,
            output_tokens: 7,
            quota: "monthly".into(),
            detail: "reported".into(),
        });
        assert_eq!(usage.requests, 3);
        assert_eq!(usage.input_tokens, 13);
        assert_eq!(usage.output_tokens, 12);
        assert_eq!(usage.total_tokens(), 25);
        assert_eq!(usage.quota, "monthly");
        assert_eq!(usage.detail, "reported");
        assert_eq!(u64::MAX.saturating_add(1), u64::MAX);
    }

    #[test]
    fn agent_params_are_snapshotted_in_task_params() {
        let params = TaskParams {
            max_items: 0,
            max_llm_summaries: 0,
            mode: TASK_KIND_AGENT_RUN.to_string(),
            agent: Some(AgentRunParams {
                backend: "opencode".into(),
                model: "opencode/kimi-k2.5-free".into(),
                prompt: "fix the bug".into(),
                cwd: "C:/repo".into(),
                repository: "repo".into(),
                permission: "read_only".into(),
                sandbox: true,
                max_turns: 40,
                timeout_secs: 600,
                budget_tokens: Some(10_000),
                fork_from: Some("ses-1".into()),
            }),
            similarity_min: None,
            momentum_acc: None,
            cluster_id: None,
            invariant_id: None,
            decision_subject: None,
            decision_reason: None,
            decision_policy: None,
            decision_evidence: None,
        };
        let value = serde_json::to_value(&params).expect("serialize");
        assert_eq!(value["mode"], TASK_KIND_AGENT_RUN);
        assert_eq!(value["agent"]["backend"], "opencode");
        assert_eq!(value["agent"]["budget_tokens"], 10_000);
        let round_trip: TaskParams = serde_json::from_value(value).expect("deserialize");
        assert_eq!(round_trip, params);

        // Pre-S6 rows have no `agent` key: they still decode.
        let legacy: TaskParams = serde_json::from_value(json!({
            "max_items": 20,
            "max_llm_summaries": 10,
            "mode": TASK_KIND_MEMORY_CONSOLIDATE,
        }))
        .expect("legacy params");
        assert!(legacy.agent.is_none());
    }

    #[test]
    fn cancel_queued_sql_shape() {
        let sql = cancel_queued_task_sql(ID).unwrap();
        // WQ-8 R6: native terminal status; the marker stays in `error`.
        assert!(sql.contains("status = 'cancelled'"));
        assert!(sql.contains("error = 'cancelled'"));
        assert!(sql.contains("active_key = NONE"));
        assert!(sql.contains("finished_at = time::now()"));
        assert!(sql.contains("WHERE status = 'queued'"));
        assert!(sql.contains("RETURN AFTER"));
        assert_eq!(
            cancel_queued_task_sql("not-an-id"),
            Err(TaskModelError::UnsafeRecordId)
        );
    }

    /// WQ-8 A5: a foreign process only raises the flag on a running task; the
    /// owner observes it through the heartbeat/checkpoint `RETURN AFTER` row.
    #[test]
    fn request_cancel_sql_shape() {
        let sql = request_cancel_task_sql(ID).unwrap();
        assert!(sql.contains("cancel_requested = true"));
        assert!(sql.contains("WHERE status = 'running'"));
        assert!(sql.contains("RETURN AFTER"));
        assert!(
            !sql.contains("status = 'cancelled'"),
            "the foreign process must never write the terminal status: {sql}"
        );
        assert_eq!(
            request_cancel_task_sql("not-an-id"),
            Err(TaskModelError::UnsafeRecordId)
        );
        // The owner reads the flag back from the fenced writes.
        let heartbeat = heartbeat_task_sql(ID, &TaskPolicy::default()).unwrap();
        assert!(heartbeat.contains("RETURN AFTER"));
        let checkpoint = checkpoint_task_sql(ID).unwrap();
        assert!(checkpoint.contains("RETURN AFTER"));
    }

    #[test]
    fn clamp_matrix() {
        let low = TaskPolicy::new(0, 0, 0, 0);
        assert_eq!(low.lease_secs(), LEASE_SECS_MIN);
        assert_eq!(low.heartbeat_secs(), 1);
        assert_eq!(low.max_recoveries(), MAX_RECOVERIES_MIN);
        assert_eq!(low.retention_days(), RETENTION_DAYS_MIN);

        let high = TaskPolicy::new(10_000, 10_000, 99, 10_000);
        assert_eq!(high.lease_secs(), LEASE_SECS_MAX);
        assert_eq!(high.heartbeat_secs(), LEASE_SECS_MAX / 2);
        assert_eq!(high.max_recoveries(), MAX_RECOVERIES_MAX);
        assert_eq!(high.retention_days(), RETENTION_DAYS_MAX);

        let default = TaskPolicy::default();
        assert_eq!(default.lease_secs(), DEFAULT_LEASE_SECS);
        assert_eq!(default.heartbeat_secs(), DEFAULT_HEARTBEAT_SECS);
        assert_eq!(default.lease_literal(), "30s");
        assert_eq!(default.retention_literal(), "30d");

        // Heartbeat never exceeds half the (clamped) lease.
        let policy = TaskPolicy::new(20, 20, 3, 30);
        assert_eq!(policy.heartbeat_secs(), 10);
    }

    /// The shipped `tasks.*` defaults and the pure policy defaults must not
    /// drift: the server builds the policy from the config values.
    #[test]
    fn config_defaults_match_policy() {
        let cfg = ibis_core::config::TasksConfig::default();
        let policy = TaskPolicy::new(
            cfg.lease_secs,
            cfg.heartbeat_secs,
            cfg.max_recoveries,
            cfg.retention_days,
        );
        assert_eq!(policy, TaskPolicy::default());
    }
}
