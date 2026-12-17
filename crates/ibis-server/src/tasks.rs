//! E16 — durable task store and runner for long passes.
//!
//! The store is a thin adapter over [`ibis_db::executor::Executor`]; the
//! runner owns the lease/fencing protocol and the checkpoint writer. Both are
//! fail-open at the caller: a bookkeeping error logs a warning and the pass
//! still runs without a lease (§4.6).

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use surrealdb::types::{Datetime, RecordId, SurrealValue, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use ibis_db::executor::{Executor, QueryOutcome, Vars};
use ibis_db::ids::record_id_to_plain;
use ibis_optimization::tasks::{
    active_key, cancel_queued_task_sql, checkpoint_task_sql, claim_task_sql, create_task_sql,
    finish_task_sql, heartbeat_task_sql, new_task_id, prune_task_sql, recovery_cancel_sql,
    recovery_fail_sql, recovery_requeue_sql, remaining_summaries, request_cancel_task_sql,
    requeue_task_sql, task_record_id, AgentCheckpoint, AgentRunParams, PassCheckpoint,
    TaskCheckpoint, TaskModelError, TaskParams, TaskPolicy, TaskStatus, TASK_CANCELLED_ERROR,
    TASK_CANCELLED_PREFIX, TASK_KIND_AGENT_RUN, TASK_KIND_DECAY_SWEEP,
    TASK_KIND_MEMORY_CONSOLIDATE, TASK_KIND_MEMORY_REFLECT,
};
use ibis_optimization::Optimizer;

/// WQ-9 T2.4: enqueue the `memory_reflect` task the ingest hook requested.
///
/// The cooldown claim already happened inside the hook (enforce mode only);
/// this helper adds the project-level cap and the UNIQUE `active_key` barrier
/// (one task per cluster). T2.5 executes the queued task.
pub async fn enqueue_reflection(
    tasks: &TaskRunner,
    project: &str,
    dynamics: &ibis_search::memory::dynamics::ingest::DynamicsEventOutcome,
    actor: &str,
    max_tasks: usize,
) {
    if !dynamics.reflection_queued {
        return;
    }
    if max_tasks > 0 {
        match tasks.active().await {
            Ok(active) => {
                let queued = active
                    .iter()
                    .filter(|row| {
                        row.kind == TASK_KIND_MEMORY_REFLECT
                            && row.project.as_deref() == Some(project)
                    })
                    .count();
                if queued >= max_tasks {
                    tracing::info!(
                        "memory_reflect: {queued} active task(s) for {project} reach the cap \
                         ({max_tasks}); cluster {} stays queued by cooldown only",
                        dynamics.cluster_id
                    );
                    return;
                }
            }
            Err(err) => tracing::warn!("memory_reflect: active task discovery failed: {err}"),
        }
    }
    let task = match NewTask::memory_reflect(
        project,
        &dynamics.cluster_id,
        dynamics.invariant_id.as_deref(),
        dynamics.momentum,
        actor,
    ) {
        Ok(task) => task,
        Err(err) => {
            tracing::warn!("memory_reflect: invalid task envelope: {err}");
            return;
        }
    };
    match tasks.enqueue(task).await {
        Ok(CreateOutcome::Created(row)) => tracing::info!(
            target: "memory_reflect",
            cluster = %dynamics.cluster_id,
            task = %record_id_to_plain(&row.id),
            "memory_reflect_queued"
        ),
        Ok(CreateOutcome::Existing(row)) => tracing::debug!(
            target: "memory_reflect",
            cluster = %dynamics.cluster_id,
            task = %record_id_to_plain(&row.id),
            "memory_reflect_already_queued"
        ),
        Err(err) => tracing::warn!(
            "memory_reflect: could not queue cluster {}: {err}",
            dynamics.cluster_id
        ),
    }
}

/// A `task` row as decoded from SurrealDB.
#[derive(Debug, Clone, Serialize, SurrealValue)]
pub struct TaskRow {
    pub id: RecordId,
    pub kind: String,
    pub status: String,
    pub project: Option<String>,
    pub params: Option<TaskParams>,
    pub checkpoint: Option<TaskCheckpoint>,
    pub active_key: Option<String>,
    pub lease_owner: Option<String>,
    pub lease_epoch: i64,
    pub lease_expires_at: Option<Datetime>,
    pub claims: i64,
    pub recoveries: i64,
    /// WQ-8 A5: durable cross-process cancel fence. Defaulted so rows written
    /// before the migration still decode.
    #[surreal(default)]
    pub cancel_requested: bool,
    pub error: Option<String>,
    pub requested_by: Option<String>,
    pub created_at: Datetime,
    pub updated_at: Datetime,
    pub claimed_at: Option<Datetime>,
    pub finished_at: Option<Datetime>,
}

/// `tasks/get` status decision for one durable row (the SEP-2663 projection).
/// WQ-8 R6: the native `cancelled` value maps directly; pre-R6 rows (terminal
/// `failed` + the `cancelled` marker in `error`) keep projecting as cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskDisplayStatus {
    Queued,
    Running,
    Completed,
    Cancelled,
    Failed,
}

impl TaskRow {
    /// Single source of truth for the MCP status projection (used by
    /// `tasks/get` and asserted by the live task tests).
    pub fn display_status(&self) -> TaskDisplayStatus {
        match self.status.as_str() {
            "queued" => TaskDisplayStatus::Queued,
            "running" => TaskDisplayStatus::Running,
            "completed" => TaskDisplayStatus::Completed,
            "cancelled" => TaskDisplayStatus::Cancelled,
            "failed"
                if self
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .trim_start()
                    .starts_with(TASK_CANCELLED_ERROR) =>
            {
                TaskDisplayStatus::Cancelled
            }
            _ => TaskDisplayStatus::Failed,
        }
    }
}

/// A task to create, with the parameter snapshot it must resume with.
#[derive(Debug, Clone)]
pub struct NewTask {
    pub kind: String,
    pub project: String,
    pub params: TaskParams,
    pub active_key: String,
    pub actor: String,
}

impl NewTask {
    /// Builds the v1 `memory_consolidate` task envelope with the daemon-loop
    /// merge floor (`Optimizer::dup_similarity_min`, default 0.80).
    pub fn memory_consolidate(
        project: &str,
        max_items: usize,
        max_llm_summaries: usize,
        actor: &str,
    ) -> Result<Self, TaskModelError> {
        Self::memory_consolidate_with_similarity(project, max_items, max_llm_summaries, actor, None)
    }

    /// F6: the explicit `memory_consolidate` tool snapshots the safe merge
    /// floor in the task params, so a resume (another process, a degraded
    /// store, the daemon runner) applies the same bar instead of the live
    /// config. `None` keeps the daemon-loop behavior.
    pub fn memory_consolidate_with_similarity(
        project: &str,
        max_items: usize,
        max_llm_summaries: usize,
        actor: &str,
        similarity_min: Option<f64>,
    ) -> Result<Self, TaskModelError> {
        Ok(NewTask {
            kind: TASK_KIND_MEMORY_CONSOLIDATE.to_string(),
            project: project.trim().to_string(),
            params: TaskParams {
                max_items: max_items as u64,
                max_llm_summaries: max_llm_summaries as u64,
                mode: TASK_KIND_MEMORY_CONSOLIDATE.to_string(),
                agent: None,
                momentum_acc: None,
                cluster_id: None,
                invariant_id: None,
                similarity_min,
                decision_subject: None,
                decision_reason: None,
                decision_policy: None,
                decision_evidence: None,
            },
            active_key: active_key(TASK_KIND_MEMORY_CONSOLIDATE, project)?,
            actor: actor.to_string(),
        })
    }

    /// Builds the WQ-9 T2.4 `memory_reflect` envelope. One task per cluster
    /// (`active_key = memory_reflect:<cluster_id>`); the `active_key` UNIQUE
    /// guard is the second barrier behind the cooldown claim. T2.5 executes
    /// it (priority + `SURPRISE:`/`INVARIANT:` prompt).
    pub fn memory_reflect(
        project: &str,
        cluster_id: &str,
        invariant_id: Option<&str>,
        momentum: Option<f64>,
        actor: &str,
    ) -> Result<Self, TaskModelError> {
        Ok(NewTask {
            kind: TASK_KIND_MEMORY_REFLECT.to_string(),
            project: project.trim().to_string(),
            params: TaskParams {
                max_items: 1,
                max_llm_summaries: 0,
                mode: TASK_KIND_MEMORY_REFLECT.to_string(),
                agent: None,
                momentum_acc: momentum,
                cluster_id: Some(cluster_id.trim().to_string()),
                invariant_id: invariant_id
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string),
                similarity_min: None,
                decision_subject: None,
                decision_reason: None,
                decision_policy: None,
                decision_evidence: None,
            },
            active_key: active_key(TASK_KIND_MEMORY_REFLECT, cluster_id)?,
            actor: actor.to_string(),
        })
    }

    /// Builds the WQ-13 B5 identity continuation envelope.
    ///
    /// The task is the **recorded abstention** of an identity decision: it is
    /// a `memory_reflect` task with `cluster_id = None` (so the cluster
    /// reflection pass skips it) and the additive `decision_*` params that the
    /// `ibis identity resolve` surface reads. The `active_key` is unique per
    /// decision subject (`memory_reflect:identity:<subject>`) and cannot
    /// collide with the cluster key `memory_reflect:<cluster_id>`.
    pub fn identity_reflection(
        project: &str,
        subject: &str,
        reason: &str,
        policy: &str,
        evidence: &str,
        actor: &str,
    ) -> Result<Self, TaskModelError> {
        let subject = subject.trim();
        let project = project.trim();
        if project.is_empty() {
            return Err(TaskModelError::EmptyProject);
        }
        if subject.is_empty() {
            return Err(TaskModelError::EmptySubject);
        }
        Ok(NewTask {
            kind: TASK_KIND_MEMORY_REFLECT.to_string(),
            project: project.to_string(),
            params: TaskParams {
                max_items: 1,
                max_llm_summaries: 0,
                mode: TASK_KIND_MEMORY_REFLECT.to_string(),
                agent: None,
                momentum_acc: None,
                cluster_id: None,
                invariant_id: None,
                similarity_min: None,
                decision_subject: Some(subject.to_string()),
                decision_reason: Some(reason.trim().to_string()),
                decision_policy: Some(policy.trim().to_string()),
                decision_evidence: Some(evidence.to_string()),
            },
            active_key: active_key(TASK_KIND_MEMORY_REFLECT, &format!("identity:{subject}"))?,
            actor: actor.to_string(),
        })
    }

    /// Builds the WQ-13 C2 promotion abstention envelope.
    ///
    /// The tense case (the invariance score clears the confidence threshold
    /// but the row confidence does not) is recorded as a `memory_reflect`
    /// decision task with `cluster_id = None` (the cluster reflection pass
    /// skips it, exactly like the identity task). The subject is
    /// `promotion:<memory-id>` and the `active_key` is unique per memory, so a
    /// second weekly pass joins the queued task instead of duplicating it.
    pub fn promotion_reflection(
        project: &str,
        memory_id: &str,
        reason: &str,
        evidence: &str,
        actor: &str,
    ) -> Result<Self, TaskModelError> {
        let memory_id = memory_id.trim();
        let project = project.trim();
        if project.is_empty() {
            return Err(TaskModelError::EmptyProject);
        }
        if memory_id.is_empty() {
            return Err(TaskModelError::EmptySubject);
        }
        let subject = format!("promotion:{memory_id}");
        Ok(NewTask {
            kind: TASK_KIND_MEMORY_REFLECT.to_string(),
            project: project.to_string(),
            params: TaskParams {
                max_items: 1,
                max_llm_summaries: 0,
                mode: TASK_KIND_MEMORY_REFLECT.to_string(),
                agent: None,
                momentum_acc: None,
                cluster_id: None,
                invariant_id: None,
                similarity_min: None,
                decision_subject: Some(subject.clone()),
                decision_reason: Some(reason.trim().to_string()),
                decision_policy: Some("task".to_string()),
                decision_evidence: Some(evidence.to_string()),
            },
            active_key: active_key(TASK_KIND_MEMORY_REFLECT, &subject)?,
            actor: actor.to_string(),
        })
    }

    /// Builds the WQ-13 C4 cross-scope conflict envelope.
    ///
    /// A conflict inside a scope is the recorded abstention of the D3/D3a
    /// governance decision: a `memory_reflect` task with `cluster_id = None`
    /// (the cluster reflection pass skips it, exactly like the identity and
    /// promotion tasks), the scope as the project, the conflict subject
    /// `conflict:<scope>:<key>` and the full claim list in
    /// `decision_evidence`. The `active_key` is unique per conflict, so a
    /// second detection pass joins the queued task instead of duplicating it.
    pub fn conflict_reflection(
        scope: &str,
        key: &str,
        reason: &str,
        evidence: &str,
        actor: &str,
    ) -> Result<Self, TaskModelError> {
        let scope = scope.trim();
        let key = key.trim();
        if scope.is_empty() {
            return Err(TaskModelError::EmptyProject);
        }
        if key.is_empty() {
            return Err(TaskModelError::EmptySubject);
        }
        let subject = format!("conflict:{scope}:{key}");
        Ok(NewTask {
            kind: TASK_KIND_MEMORY_REFLECT.to_string(),
            project: scope.to_string(),
            params: TaskParams {
                max_items: 1,
                max_llm_summaries: 0,
                mode: TASK_KIND_MEMORY_REFLECT.to_string(),
                agent: None,
                momentum_acc: None,
                cluster_id: None,
                invariant_id: None,
                similarity_min: None,
                decision_subject: Some(subject.clone()),
                decision_reason: Some(reason.trim().to_string()),
                decision_policy: Some("task".to_string()),
                decision_evidence: Some(evidence.to_string()),
            },
            active_key: active_key(TASK_KIND_MEMORY_REFLECT, &subject)?,
            actor: actor.to_string(),
        })
    }

    /// Builds the WQ-9 T3.5 daily `decay_sweep` envelope. One task per store
    /// (`project = "system"`), so the `active_key` UNIQUE guard is the
    /// cross-process barrier for the sweep.
    pub fn decay_sweep(batch: usize) -> Result<Self, TaskModelError> {
        Ok(NewTask {
            kind: TASK_KIND_DECAY_SWEEP.to_string(),
            project: "system".to_string(),
            params: TaskParams {
                max_items: batch.max(1) as u64,
                max_llm_summaries: 0,
                mode: TASK_KIND_DECAY_SWEEP.to_string(),
                agent: None,
                momentum_acc: None,
                cluster_id: None,
                invariant_id: None,
                similarity_min: None,
                decision_subject: None,
                decision_reason: None,
                decision_policy: None,
                decision_evidence: None,
            },
            active_key: active_key(TASK_KIND_DECAY_SWEEP, "system")?,
            actor: "decay_sweep".to_string(),
        })
    }

    /// Builds the WQ-8 S6 `agent_run` envelope. The project is the repository
    /// working directory, so one delegated run per repository is active at a
    /// time (the UNIQUE `active_key` guard); a second request joins the
    /// running one instead of spawning a competing session.
    pub fn agent_run(params: AgentRunParams, actor: &str) -> Result<Self, TaskModelError> {
        let project = params.cwd.trim().to_string();
        Ok(NewTask {
            kind: TASK_KIND_AGENT_RUN.to_string(),
            project: project.clone(),
            params: TaskParams {
                max_items: 0,
                max_llm_summaries: 0,
                mode: TASK_KIND_AGENT_RUN.to_string(),
                agent: Some(params),
                momentum_acc: None,
                cluster_id: None,
                invariant_id: None,
                similarity_min: None,
                decision_subject: None,
                decision_reason: None,
                decision_policy: None,
                decision_evidence: None,
            },
            active_key: active_key(TASK_KIND_AGENT_RUN, &project)?,
            actor: actor.to_string(),
        })
    }
}

/// Result of `create_or_get`: the row is active either way.
#[derive(Debug, Clone)]
pub enum CreateOutcome {
    Created(TaskRow),
    Existing(TaskRow),
}

/// Boot recovery counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub requeued: usize,
    pub failed: usize,
    /// WQ-8 A5: expired tasks whose durable cancel flag was set by another
    /// process are terminated as `cancelled` instead of being requeued.
    pub cancelled: usize,
}

/// Outcome of a fenced write (heartbeat/checkpoint): the lease is either still
/// ours — carrying the durable `cancel_requested` flag another process may have
/// raised — or lost to a takeover (zero rows updated).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseCheck {
    Alive { cancel_requested: bool },
    Fenced,
}

/// Store seam: the runner is tested against a fake implementation.
#[async_trait]
pub trait TaskStore: Send + Sync {
    async fn create_or_get(&self, task: NewTask) -> Result<CreateOutcome, String>;
    async fn claim(
        &self,
        task_id: &str,
        owner: &str,
        policy: &TaskPolicy,
    ) -> Result<Option<TaskRow>, String>;
    async fn heartbeat(
        &self,
        task_id: &str,
        owner: &str,
        policy: &TaskPolicy,
        epoch: i64,
    ) -> Result<LeaseCheck, String>;
    async fn checkpoint(
        &self,
        task_id: &str,
        owner: &str,
        epoch: i64,
        checkpoint: &TaskCheckpoint,
    ) -> Result<LeaseCheck, String>;
    async fn finish(
        &self,
        task_id: &str,
        owner: &str,
        epoch: i64,
        terminal: TaskStatus,
        error: Option<&str>,
        checkpoint: &TaskCheckpoint,
    ) -> Result<bool, String>;
    async fn requeue(&self, task_id: &str, owner: &str, epoch: i64) -> Result<bool, String>;
    /// WQ-8 S6: terminal cancellation of a task that has not been claimed.
    async fn cancel_queued(&self, task_id: &str) -> Result<bool, String>;
    /// WQ-8 A5: raise the durable cancel flag on a running task owned by
    /// another process. `false` means the row is not running.
    async fn request_cancel(&self, task_id: &str) -> Result<bool, String>;
    async fn recover_expired(&self, max_recoveries: u32) -> Result<RecoveryReport, String>;
    async fn prune(&self, retention_days: u64) -> Result<usize, String>;
    async fn get(&self, task_id: &str) -> Result<Option<TaskRow>, String>;
    async fn active(&self) -> Result<Vec<TaskRow>, String>;
    /// WQ-9 T2.5: queued `memory_reflect` tasks, highest cluster momentum
    /// first, then oldest first. The default sorts the `active()` window in
    /// Rust; the SQL store may override it with a server-side order.
    async fn active_reflections(&self) -> Result<Vec<TaskRow>, String> {
        let mut rows: Vec<TaskRow> = self
            .active()
            .await?
            .into_iter()
            .filter(|row| {
                // WQ-13 B5: an identity continuation task is a `memory_reflect`
                // with `cluster_id = None`; it is the recorded abstention and
                // must stay queued for `ibis identity resolve`, never enter the
                // cluster reflection pass.
                row.kind == TASK_KIND_MEMORY_REFLECT
                    && row.status == "queued"
                    && row
                        .params
                        .as_ref()
                        .and_then(|params| params.cluster_id.as_ref())
                        .is_some()
            })
            .collect();
        rows.sort_by(|a, b| {
            let a_momentum = a
                .params
                .as_ref()
                .and_then(|params| params.momentum_acc)
                .unwrap_or(0.0);
            let b_momentum = b
                .params
                .as_ref()
                .and_then(|params| params.momentum_acc)
                .unwrap_or(0.0);
            b_momentum
                .partial_cmp(&a_momentum)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.created_at.cmp(&b.created_at))
        });
        Ok(rows)
    }
}

/// SurrealDB-backed store: binds values, executes the pure SQL builders, and
/// decodes typed rows.
pub struct DbTaskStore {
    exec: Arc<dyn Executor>,
}

impl DbTaskStore {
    pub fn new(exec: Arc<dyn Executor>) -> Self {
        DbTaskStore { exec }
    }

    async fn query_rows(&self, sql: &str, vars: Vars) -> Result<Vec<TaskRow>, String> {
        let outcome = self
            .exec
            .smart_query(sql, vars)
            .await
            .map_err(|e| e.to_string())?;
        outcome.rows::<TaskRow>(sql).map_err(|e| e.to_string())
    }

    async fn find_active(&self, key: &str) -> Result<Option<TaskRow>, String> {
        let sql = "SELECT * FROM task WHERE active_key = $active_key LIMIT 1;";
        let mut vars = Vars::new();
        vars.insert("active_key".into(), Value::from_t(key));
        Ok(self.query_rows(sql, vars).await?.into_iter().next())
    }

    fn count_rows(outcome: &QueryOutcome) -> usize {
        match outcome.first() {
            Some(Value::Array(rows)) => rows.len(),
            _ => 0,
        }
    }

    /// One fenced write returns its `RETURN AFTER` row; zero rows is a fence.
    fn lease_check(row: Option<TaskRow>) -> LeaseCheck {
        match row {
            Some(row) => LeaseCheck::Alive {
                cancel_requested: row.cancel_requested,
            },
            None => LeaseCheck::Fenced,
        }
    }
}

#[async_trait]
impl TaskStore for DbTaskStore {
    async fn create_or_get(&self, task: NewTask) -> Result<CreateOutcome, String> {
        if let Some(row) = self.find_active(&task.active_key).await? {
            return Ok(CreateOutcome::Existing(row));
        }
        let id = new_task_id();
        let sql = create_task_sql(&id).map_err(|e| e.to_string())?;
        let mut vars = Vars::new();
        vars.insert("kind".into(), Value::from_t(task.kind.as_str()));
        vars.insert("project".into(), Value::from_t(task.project.as_str()));
        vars.insert("params".into(), Value::from_t(task.params.clone()));
        vars.insert("active_key".into(), Value::from_t(task.active_key.as_str()));
        vars.insert("actor".into(), Value::from_t(task.actor.as_str()));
        match self.exec.smart_query(&sql, vars).await {
            Ok(outcome) => {
                let mut rows = outcome.rows::<TaskRow>(&sql).map_err(|e| e.to_string())?;
                rows.pop()
                    .map(CreateOutcome::Created)
                    .ok_or_else(|| "task create returned no row (UNIQUE race?)".to_string())
            }
            Err(err) => {
                // The UNIQUE index resolves the race: return the winner if it
                // exists, otherwise surface the original error.
                if let Some(row) = self.find_active(&task.active_key).await? {
                    Ok(CreateOutcome::Existing(row))
                } else {
                    Err(err.to_string())
                }
            }
        }
    }

    async fn claim(
        &self,
        task_id: &str,
        owner: &str,
        policy: &TaskPolicy,
    ) -> Result<Option<TaskRow>, String> {
        let sql = claim_task_sql(task_id, policy).map_err(|e| e.to_string())?;
        let mut vars = Vars::new();
        vars.insert("owner".into(), Value::from_t(owner));
        Ok(self.query_rows(&sql, vars).await?.into_iter().next())
    }

    async fn heartbeat(
        &self,
        task_id: &str,
        owner: &str,
        policy: &TaskPolicy,
        epoch: i64,
    ) -> Result<LeaseCheck, String> {
        let sql = heartbeat_task_sql(task_id, policy).map_err(|e| e.to_string())?;
        let mut vars = Vars::new();
        vars.insert("owner".into(), Value::from_t(owner));
        vars.insert("epoch".into(), Value::from_t(epoch));
        let mut rows = self.query_rows(&sql, vars).await?;
        Ok(Self::lease_check(rows.pop()))
    }

    async fn checkpoint(
        &self,
        task_id: &str,
        owner: &str,
        epoch: i64,
        checkpoint: &TaskCheckpoint,
    ) -> Result<LeaseCheck, String> {
        let sql = checkpoint_task_sql(task_id).map_err(|e| e.to_string())?;
        let mut vars = Vars::new();
        vars.insert("owner".into(), Value::from_t(owner));
        vars.insert("epoch".into(), Value::from_t(epoch));
        vars.insert("checkpoint".into(), Value::from_t(checkpoint.clone()));
        let mut rows = self.query_rows(&sql, vars).await?;
        Ok(Self::lease_check(rows.pop()))
    }

    async fn finish(
        &self,
        task_id: &str,
        owner: &str,
        epoch: i64,
        terminal: TaskStatus,
        error: Option<&str>,
        checkpoint: &TaskCheckpoint,
    ) -> Result<bool, String> {
        let sql = finish_task_sql(task_id, terminal).map_err(|e| e.to_string())?;
        let mut vars = Vars::new();
        vars.insert("owner".into(), Value::from_t(owner));
        vars.insert("epoch".into(), Value::from_t(epoch));
        vars.insert(
            "error".into(),
            error.map(Value::from_t).unwrap_or(Value::None),
        );
        vars.insert("checkpoint".into(), Value::from_t(checkpoint.clone()));
        Ok(!self.query_rows(&sql, vars).await?.is_empty())
    }

    async fn requeue(&self, task_id: &str, owner: &str, epoch: i64) -> Result<bool, String> {
        let sql = requeue_task_sql(task_id).map_err(|e| e.to_string())?;
        let mut vars = Vars::new();
        vars.insert("owner".into(), Value::from_t(owner));
        vars.insert("epoch".into(), Value::from_t(epoch));
        Ok(!self.query_rows(&sql, vars).await?.is_empty())
    }

    async fn cancel_queued(&self, task_id: &str) -> Result<bool, String> {
        let sql = cancel_queued_task_sql(task_id).map_err(|e| e.to_string())?;
        Ok(!self.query_rows(&sql, Vars::new()).await?.is_empty())
    }

    async fn request_cancel(&self, task_id: &str) -> Result<bool, String> {
        let sql = request_cancel_task_sql(task_id).map_err(|e| e.to_string())?;
        Ok(!self.query_rows(&sql, Vars::new()).await?.is_empty())
    }

    async fn recover_expired(&self, max_recoveries: u32) -> Result<RecoveryReport, String> {
        let mut vars = Vars::new();
        vars.insert(
            "max_recoveries".into(),
            Value::from_t(max_recoveries as i64),
        );
        // WQ-8 A5: a pending cancel whose owner died ends terminal first, so
        // the requeue pass below cannot resurrect it.
        let cancelled = self
            .exec
            .smart_query(recovery_cancel_sql(), Vars::new())
            .await
            .map_err(|e| e.to_string())?;
        let requeued = self
            .exec
            .smart_query(recovery_requeue_sql(), vars.clone())
            .await
            .map_err(|e| e.to_string())?;
        let failed = self
            .exec
            .smart_query(recovery_fail_sql(), vars)
            .await
            .map_err(|e| e.to_string())?;
        Ok(RecoveryReport {
            requeued: Self::count_rows(&requeued),
            failed: Self::count_rows(&failed),
            cancelled: Self::count_rows(&cancelled),
        })
    }

    async fn prune(&self, retention_days: u64) -> Result<usize, String> {
        let sql = prune_task_sql(retention_days);
        let outcome = self
            .exec
            .smart_query(&sql, Vars::new())
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self::count_rows(&outcome))
    }

    async fn get(&self, task_id: &str) -> Result<Option<TaskRow>, String> {
        let id = task_record_id(task_id).map_err(|e| e.to_string())?;
        let sql = format!("SELECT * FROM {id};");
        Ok(self.query_rows(&sql, Vars::new()).await?.into_iter().next())
    }

    async fn active(&self) -> Result<Vec<TaskRow>, String> {
        let sql = "SELECT * FROM task WHERE status IN ['queued', 'running'] \
                   ORDER BY created_at ASC;";
        self.query_rows(sql, Vars::new()).await
    }
}

/// One pass executed under a task lease. `params` is the snapshot stored on
/// the task row (resume must use it, not the live config).
pub trait TaskPass: Send + Sync {
    fn run<'a>(
        &'a self,
        params: &'a TaskParams,
        checkpoint: Option<&'a dyn PassCheckpoint>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
}

/// Production pass: the consolidation loop with the checkpoint seam.
struct OptimizerPass<'a> {
    optimizer: &'a Optimizer,
    project: &'a str,
}

impl TaskPass for OptimizerPass<'_> {
    fn run<'a>(
        &'a self,
        params: &'a TaskParams,
        checkpoint: Option<&'a dyn PassCheckpoint>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            self.optimizer
                .consolidate_loop_with_similarity(
                    self.project,
                    params.max_items as usize,
                    checkpoint,
                    params.similarity_min,
                )
                .await
        })
    }
}

/// WQ-9 T2.5: the `memory_reflect` pass. The E16 runner has already claimed
/// the task; the optimizer executes one reflection for `params.cluster_id`.
struct ReflectionPass<'a> {
    optimizer: &'a Optimizer,
    project: &'a str,
}

impl TaskPass for ReflectionPass<'_> {
    fn run<'a>(
        &'a self,
        params: &'a TaskParams,
        _checkpoint: Option<&'a dyn PassCheckpoint>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let cluster_id = params
                .cluster_id
                .as_deref()
                .ok_or_else(|| "memory_reflect task has no cluster_id".to_string())?;
            self.optimizer
                .reflect_cluster(
                    self.project,
                    cluster_id,
                    params.invariant_id.as_deref(),
                    params.momentum_acc,
                )
                .await
        })
    }
}

/// WQ-9 T3.5: the daily decay sweep pass. The E16 runner owns the lease; the
/// search service owns the batched SQL and the pure decay decisions.
struct DecaySweepPass<'a> {
    search: &'a ibis_search::SearchService,
}

impl TaskPass for DecaySweepPass<'_> {
    fn run<'a>(
        &'a self,
        params: &'a TaskParams,
        _checkpoint: Option<&'a dyn PassCheckpoint>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            self.search
                .decay_sweep(params.max_items as usize)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }
}

/// Terminal outcome of a runner attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskRunOutcome {
    Completed {
        task_id: String,
    },
    Failed {
        task_id: String,
        error: String,
    },
    /// WQ-8 S6: the task was cancelled cooperatively (session aborted).
    Cancelled {
        task_id: String,
    },
    Requeued {
        task_id: String,
    },
    AlreadyRunning {
        task_id: String,
    },
    LeaseLost {
        task_id: String,
        /// Actionable fencing detail: who owns the row now (or that it is
        /// gone), so an operator can see why the terminal write was refused.
        reason: String,
    },
    /// Store unavailable: the pass ran without a lease (§4.6).
    Degraded {
        reason: String,
    },
}

/// Result of `tasks/cancel` (or the task resource cancel path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The local runner owns a live session: the cancel token fired and the
    /// session was aborted; the runner marks the row terminal.
    Signalled,
    /// The task was still queued: it is now terminal (cancelled) and will
    /// never run.
    Cancelled,
    /// WQ-8 A5: the task is running in another process. The durable
    /// `cancel_requested` flag is set and that owner aborts at its next
    /// heartbeat/checkpoint; the row stays `running` until it does.
    Requested { task_id: String },
    /// The task already reached a terminal state; nothing to do.
    AlreadyFinished { status: String },
}

/// A claimed task ready to run, plus the fallback params if the row lost them.
#[derive(Debug)]
pub struct TaskStart {
    pub row: TaskRow,
    pub created: bool,
    fallback_params: TaskParams,
}

/// Result of the create+claim phase.
#[derive(Debug)]
pub enum TaskBegin {
    Claimed(Box<TaskStart>),
    AlreadyRunning {
        task_id: String,
        status: String,
        attempts: i64,
    },
    Degraded {
        params: Box<TaskParams>,
        reason: String,
    },
}

/// Optional sink for resource notifications (create/claim/finish).
pub trait TaskEvents: Send + Sync {
    fn task_changed(&self, task_id: &str);
}

/// `TaskEvents` adapter: fires `ibis://tasks` and `ibis://tasks/{id}` on the
/// shared subscription registry (state is weak to avoid an Arc cycle).
pub struct ResourceTaskEvents {
    state: std::sync::Weak<crate::state::AppState>,
}

impl ResourceTaskEvents {
    pub fn new(state: std::sync::Weak<crate::state::AppState>) -> Self {
        ResourceTaskEvents { state }
    }
}

impl TaskEvents for ResourceTaskEvents {
    fn task_changed(&self, task_id: &str) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let key = task_id
            .trim_start_matches("task:")
            .trim_matches(|c| c == '\u{27e8}' || c == '\u{27e9}')
            .to_string();
        let forms = [
            task_id.to_string(),
            key.clone(),
            format!("task:\u{27e8}{key}\u{27e9}"),
        ];
        tokio::spawn(async move {
            state.resource_subs.fire(crate::resources::TASKS_URI).await;
            for form in forms {
                state
                    .resource_subs
                    .fire(&format!("{}/{}", crate::resources::TASKS_URI, form))
                    .await;
            }
            // WQ-15: mirror the task transition onto the activity bus. The row
            // read is best-effort; a missing row only means the event is
            // skipped, never that the transition failed.
            if let Some(tasks) = state.tasks() {
                if let Ok(Some(row)) = tasks.get(&key).await {
                    let message = match row.status.as_str() {
                        "queued" => Some("queued"),
                        "running" => Some("running"),
                        _ => None,
                    };
                    crate::activity::global().task_changed(
                        &key,
                        &row.kind,
                        &row.status,
                        row.project.as_deref(),
                        message,
                        row.error.as_deref(),
                    );
                }
            }
        });
    }
}

/// Lease/fencing/checkpoint owner for one process.
pub struct TaskRunner {
    store: Arc<dyn TaskStore>,
    policy: TaskPolicy,
    owner: String,
    shutdown: CancellationToken,
    events: Mutex<Option<Arc<dyn TaskEvents>>>,
    /// WQ-8 S6: sessions started by this runner, keyed by task id.
    controls: Arc<crate::agent_run::AgentRunControl>,
    /// WQ-8 S6: the process-wide loopback approval queue.
    approvals: Arc<crate::approvals::ApprovalsQueue>,
}

impl TaskRunner {
    pub fn new(store: Arc<dyn TaskStore>, policy: TaskPolicy, shutdown: CancellationToken) -> Self {
        Self::with_runtime(
            store,
            policy,
            shutdown,
            crate::approvals::global(),
            crate::agent_run::AgentRunControl::new(),
        )
    }

    /// Test/custom-runtime constructor: explicit approval queue and session
    /// control (production uses [`TaskRunner::new`]).
    pub fn with_runtime(
        store: Arc<dyn TaskStore>,
        policy: TaskPolicy,
        shutdown: CancellationToken,
        approvals: Arc<crate::approvals::ApprovalsQueue>,
        controls: Arc<crate::agent_run::AgentRunControl>,
    ) -> Self {
        TaskRunner {
            store,
            policy,
            owner: format!("{}:{}", std::process::id(), uuid::Uuid::new_v4().simple()),
            shutdown,
            events: Mutex::new(None),
            controls,
            approvals,
        }
    }

    /// WQ-8 S6: the loopback approval queue wired to the settings API.
    pub fn approvals(&self) -> Arc<crate::approvals::ApprovalsQueue> {
        self.approvals.clone()
    }

    /// WQ-8 S6: the session-cancel registry used by `tasks/cancel`.
    pub fn control(&self) -> Arc<crate::agent_run::AgentRunControl> {
        self.controls.clone()
    }

    /// Installs the resource-notification sink (after `AppState` exists).
    pub fn set_events(&self, events: Option<Arc<dyn TaskEvents>>) {
        *self.events.lock().unwrap() = events;
    }

    fn notify(&self, task_id: &str) {
        if let Some(events) = self.events.lock().unwrap().as_ref() {
            events.task_changed(task_id);
        }
    }

    pub fn policy(&self) -> TaskPolicy {
        self.policy
    }

    /// The durable store this runner writes through. The identity resolution
    /// surface claims/finishes its decision task through it (the runner keeps
    /// its own lease loop; this is a shared handle, not a second owner).
    pub fn store(&self) -> Arc<dyn TaskStore> {
        self.store.clone()
    }

    /// Active tasks (`queued`/`running`) for the daemon's queued-first drain.
    pub async fn active(&self) -> Result<Vec<TaskRow>, String> {
        self.store.active().await
    }

    /// WQ-9 T2.5: queued reflection tasks ordered by cluster momentum
    /// (`momentum_acc DESC, created_at ASC`).
    pub async fn active_reflections(&self) -> Result<Vec<TaskRow>, String> {
        self.store.active_reflections().await
    }

    /// WQ-9 T2.4: create (or join) a queued task without claiming it. The
    /// reflection task is executed by T2.5, so the ingest hook must not leave
    /// it `running` under a lease nobody drives. Returns the existing row when
    /// the `active_key` is already queued/running.
    pub async fn enqueue(&self, new: NewTask) -> Result<CreateOutcome, String> {
        let outcome = self.store.create_or_get(new).await?;
        if let CreateOutcome::Created(row) = &outcome {
            let task_id = record_id_to_plain(&row.id);
            tracing::info!(target: "task_created", task = %task_id, "task_created");
            self.notify(&task_id);
        }
        Ok(outcome)
    }

    /// One task row by record id (resources).
    pub async fn get(&self, task_id: &str) -> Result<Option<TaskRow>, String> {
        self.store.get(task_id).await
    }

    /// Boot recovery + retention prune. Failures are warnings, never fatal.
    pub async fn recover_and_prune(&self) {
        match self
            .store
            .recover_expired(self.policy.max_recoveries())
            .await
        {
            Ok(report) => tracing::info!(
                target: "task_recovered",
                requeued = report.requeued,
                failed = report.failed,
                "task_recovered"
            ),
            Err(err) => tracing::warn!("TaskStore: recovery failed: {err}"),
        }
        match self.store.prune(self.policy.retention_days()).await {
            Ok(pruned) => tracing::info!(target: "task_pruned", pruned, "task_pruned"),
            Err(err) => tracing::warn!("TaskStore: prune failed: {err}"),
        }
    }

    /// Runs one consolidation pass under the task envelope.
    pub async fn run_project(
        &self,
        optimizer: &Optimizer,
        project: &str,
        max_items: usize,
        max_llm_summaries: usize,
        actor: &str,
    ) -> Result<TaskRunOutcome, String> {
        let new = NewTask::memory_consolidate(project, max_items, max_llm_summaries, actor)
            .map_err(|e| e.to_string())?;
        let pass = OptimizerPass { optimizer, project };
        self.run_task(new, &pass).await
    }

    /// WQ-9 T2.5: runs one queued `memory_reflect` task under its E16 lease.
    /// `create_or_get` finds the row the ingest hook enqueued (`active_key`),
    /// so this is a claim + execute, never a duplicate task.
    pub async fn run_reflection(
        &self,
        optimizer: &Optimizer,
        project: &str,
        cluster_id: &str,
        invariant_id: Option<&str>,
        momentum: Option<f64>,
    ) -> Result<TaskRunOutcome, String> {
        let new = NewTask::memory_reflect(
            project,
            cluster_id,
            invariant_id,
            momentum,
            "memory_reflect",
        )
        .map_err(|e| e.to_string())?;
        let pass = ReflectionPass { optimizer, project };
        self.run_task(new, &pass).await
    }

    /// WQ-9 T3.5: runs one daily decay sweep under the E16 lease.
    pub async fn run_decay_sweep(
        &self,
        search: &ibis_search::SearchService,
        batch: usize,
    ) -> Result<TaskRunOutcome, String> {
        let new = NewTask::decay_sweep(batch).map_err(|e| e.to_string())?;
        let pass = DecaySweepPass { search };
        self.run_task(new, &pass).await
    }

    /// WQ-8 S6: runs one claimed `agent_run` task. The cancel token is
    /// registered before the pass so `tasks/cancel` can stop the session even
    /// between claim and start.
    pub async fn execute_agent(
        &self,
        start: TaskStart,
        pass: &crate::agent_run::AgentRunPass,
    ) -> Result<TaskRunOutcome, String> {
        let task_id = record_id_to_plain(&start.row.id);
        self.controls.ensure(&task_id);
        let span = tracing::info_span!("agent.run", task = %task_id);
        let result = self
            .execute_start(start, pass)
            .instrument(span.clone())
            .await;
        record_task_outcome(&span, &result);
        self.controls.release(&task_id);
        self.approvals.cancel_task(&task_id);
        result
    }

    /// WQ-8 S6: `tasks/cancel` / the task resource cancel path. A live local
    /// session is aborted cooperatively; a queued task is marked terminal
    /// immediately. A5: a task leased by another process is fenced — this
    /// process only raises the durable `cancel_requested` flag and the owner
    /// aborts at its next heartbeat/checkpoint.
    pub async fn cancel(&self, task_id: &str) -> Result<CancelOutcome, String> {
        let plain = plain_task_id(task_id)?;
        if self.controls.cancel(&plain).await {
            // Wake a parked `ask` request after the token is set, so the pass
            // reports a cancellation rather than a generic denial.
            self.approvals.cancel_task(&plain);
            self.notify(&plain);
            return Ok(CancelOutcome::Signalled);
        }
        self.approvals.cancel_task(&plain);
        if self.store.cancel_queued(&plain).await? {
            self.notify(&plain);
            return Ok(CancelOutcome::Cancelled);
        }
        // WQ-8 A5: a running task leased by another process. The flag is the
        // fence: this process never writes the terminal state of a foreign
        // lease, and the owner observes the request on its next fenced write.
        if self.store.request_cancel(&plain).await? {
            tracing::info!(
                target: "task_cancel_requested",
                task = %plain,
                "task_cancel_requested"
            );
            self.notify(&plain);
            return Ok(CancelOutcome::Requested { task_id: plain });
        }
        match self.store.get(&plain).await? {
            Some(row) if TaskStatus::parse(&row.status).is_some_and(TaskStatus::is_terminal) => {
                Ok(CancelOutcome::AlreadyFinished { status: row.status })
            }
            Some(row) => Err(format!(
                "task `{plain}` is `{}` and its cancellation could not be recorded; retry once \
                 the lease owner publishes the task state",
                row.status
            )),
            None => Err(format!("task `{plain}` not found")),
        }
    }

    /// WQ-8 A4: re-dispatches queued `agent_run` tasks left behind by a
    /// previous process (created but never claimed, or requeued on shutdown).
    ///
    /// The claim is the duplicate guard: only the process that wins the atomic
    /// claim runs the pass, `active_key` stays UNIQUE while the row is queued,
    /// and a task cancelled between the list and the claim is never picked up
    /// (`status = 'queued'` is part of the claim predicate). Returns the number
    /// of runs dispatched.
    pub async fn drain_queued_agent_runs(
        self: &Arc<Self>,
        cfg: Arc<ibis_core::config::Config>,
    ) -> usize {
        let registry = crate::agent_run::registry_from_config(&cfg);
        self.drain_queued_agent_runs_with(cfg, registry).await
    }

    /// Test seam for [`TaskRunner::drain_queued_agent_runs`]: the production
    /// path builds the registry from the live config.
    pub async fn drain_queued_agent_runs_with(
        self: &Arc<Self>,
        cfg: Arc<ibis_core::config::Config>,
        registry: Arc<ibis_agents::AgentRegistry>,
    ) -> usize {
        let queued: Vec<TaskRow> = match self.store.active().await {
            Ok(rows) => rows
                .into_iter()
                .filter(|row| row.kind == TASK_KIND_AGENT_RUN && row.status == "queued")
                .collect(),
            Err(err) => {
                tracing::warn!("TaskStore: boot drain could not list active tasks: {err}");
                return 0;
            }
        };
        let mut dispatched = 0;
        for row in queued {
            let task_id = record_id_to_plain(&row.id);
            match self.store.claim(&task_id, &self.owner, &self.policy).await {
                Ok(Some(claimed)) => {
                    let epoch = claimed.lease_epoch;
                    let Some(params) = claimed
                        .params
                        .clone()
                        .filter(|params| params.agent.is_some())
                    else {
                        // A claimed row with no agent parameters can never run:
                        // release the lease terminally instead of stranding it.
                        tracing::warn!(
                            "TaskStore: queued agent_run {task_id} has no agent parameters; \
                             failing it instead of re-dispatching"
                        );
                        let _ = self
                            .finish_terminal(
                                &task_id,
                                epoch,
                                TaskStatus::Failed,
                                Some("agent_run task has no agent parameters; re-create the run"),
                                &TaskCheckpoint::default(),
                            )
                            .await;
                        continue;
                    };
                    tracing::info!(target: "task_drained", task = %task_id, "task_drained");
                    self.controls.ensure(&task_id);
                    self.notify(&task_id);
                    let start = TaskStart {
                        row: claimed,
                        created: false,
                        fallback_params: params,
                    };
                    let pass = crate::agent_run::AgentRunPass::new(
                        task_id.clone(),
                        cfg.clone(),
                        registry.clone(),
                        self.approvals.clone(),
                        self.controls.clone(),
                    );
                    let runner = self.clone();
                    tokio::spawn(async move {
                        match runner.execute_agent(start, &pass).await {
                            Ok(TaskRunOutcome::Completed { task_id }) => {
                                tracing::info!("Agent run completed ({task_id})");
                            }
                            Ok(TaskRunOutcome::Cancelled { task_id }) => {
                                tracing::info!("Agent run cancelled ({task_id})");
                            }
                            Ok(TaskRunOutcome::Failed { task_id, error }) => {
                                tracing::error!("Agent run failed ({task_id}): {error}");
                            }
                            Ok(outcome) => tracing::info!("Agent run {task_id}: {outcome:?}"),
                            Err(err) => tracing::error!("Agent run {task_id} failed: {err}"),
                        }
                    });
                    dispatched += 1;
                }
                Ok(None) => {
                    // Another process claimed it (or it is no longer queued):
                    // the drain is a no-op for this row.
                    tracing::debug!("TaskStore: boot drain skipped {task_id} (claim lost)");
                }
                Err(err) => {
                    tracing::warn!("TaskStore: boot drain claim failed for {task_id}: {err}");
                }
            }
        }
        if dispatched > 0 {
            tracing::info!(target: "task_drained", count = dispatched, "task_drained");
        }
        dispatched
    }

    /// Generic runner used by tests with a fake pass/store.
    /// Creates or finds the active task and claims it. Returns before the
    /// pass runs so the tool can answer with the task id.
    pub async fn begin(&self, new: NewTask) -> Result<TaskBegin, String> {
        let fallback_params = new.params.clone();
        let is_agent_run = new.kind == TASK_KIND_AGENT_RUN;
        let created = match self.store.create_or_get(new).await {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!("TaskStore: create failed, running without lease: {err}");
                return Ok(TaskBegin::Degraded {
                    params: Box::new(fallback_params),
                    reason: err,
                });
            }
        };
        let (row, created) = match created {
            CreateOutcome::Created(row) => {
                let task_id = record_id_to_plain(&row.id);
                tracing::info!(target: "task_created", task = %task_id, "task_created");
                self.notify(&task_id);
                (row, true)
            }
            CreateOutcome::Existing(row) => (row, false),
        };
        let task_id = record_id_to_plain(&row.id);
        match self.store.claim(&task_id, &self.owner, &self.policy).await {
            Ok(Some(claimed)) => {
                tracing::info!(
                    target: "task_claimed",
                    task = %task_id,
                    epoch = claimed.lease_epoch,
                    "task_claimed"
                );
                // WQ-8 S6: register the cancel token before the caller spawns
                // the pass, so `tasks/cancel` cannot race the claim.
                if is_agent_run {
                    self.controls.ensure(&task_id);
                }
                self.notify(&task_id);
                Ok(TaskBegin::Claimed(Box::new(TaskStart {
                    row: claimed,
                    created,
                    fallback_params,
                })))
            }
            Ok(None) => {
                tracing::info!(
                    target: "task_claim_skipped",
                    task = %task_id,
                    "task_claim_skipped"
                );
                Ok(TaskBegin::AlreadyRunning {
                    task_id,
                    status: row.status,
                    attempts: row.claims,
                })
            }
            Err(err) => {
                tracing::warn!("TaskStore: claim failed, running without lease: {err}");
                Ok(TaskBegin::Degraded {
                    params: Box::new(fallback_params),
                    reason: err,
                })
            }
        }
    }

    /// Runs a claimed task with the production consolidation pass.
    pub async fn execute_project(
        &self,
        start: TaskStart,
        optimizer: &Optimizer,
        project: &str,
    ) -> Result<TaskRunOutcome, String> {
        let pass = OptimizerPass { optimizer, project };
        let span = crate::telemetry::active_memory_consolidate_span(project);
        let result = self
            .execute_start(start, &pass)
            .instrument(span.clone())
            .await;
        record_task_outcome(&span, &result);
        result
    }

    /// Runs the pass without a lease when the store failed after start.
    pub async fn run_degraded_project(
        &self,
        params: &TaskParams,
        optimizer: &Optimizer,
        project: &str,
    ) -> Result<TaskRunOutcome, String> {
        let pass = OptimizerPass { optimizer, project };
        self.run_degraded(&pass, params, "task store unavailable".into(), project)
            .await
    }

    pub async fn run_task(
        &self,
        new: NewTask,
        pass: &dyn TaskPass,
    ) -> Result<TaskRunOutcome, String> {
        let project = new.project.clone();
        match self.begin(new).await? {
            TaskBegin::Claimed(start) => {
                let span = crate::telemetry::active_memory_consolidate_span(&project);
                let result = self
                    .execute_start(*start, pass)
                    .instrument(span.clone())
                    .await;
                record_task_outcome(&span, &result);
                result
            }
            TaskBegin::AlreadyRunning { task_id, .. } => {
                Ok(TaskRunOutcome::AlreadyRunning { task_id })
            }
            TaskBegin::Degraded { params, reason } => {
                self.run_degraded(pass, &params, reason, &project).await
            }
        }
    }

    async fn execute_start(
        &self,
        start: TaskStart,
        pass: &dyn TaskPass,
    ) -> Result<TaskRunOutcome, String> {
        let claimed = start.row;
        let task_id = record_id_to_plain(&claimed.id);
        // F17: the runner's `memory.consolidate` span is the current span of
        // the instrumented `execute_start` future.
        let span = tracing::Span::current();
        crate::telemetry::record_task(&span, task_id.as_str(), claimed.recoveries.max(0) as u64);
        let epoch = claimed.lease_epoch;
        let params = claimed.params.clone().unwrap_or(start.fallback_params);
        let cap = params.max_llm_summaries as usize;
        let initial = claimed.checkpoint.clone().unwrap_or_default();
        let initial_summaries = initial.summaries_used;

        let lease_lost = Arc::new(AtomicBool::new(false));
        // WQ-8 A5: set when a heartbeat/checkpoint observes the durable
        // `cancel_requested` flag a foreign process raised.
        let cancel_seen = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(initial));
        let span_stats = Arc::new(Mutex::new(crate::telemetry::PassStats::default()));
        let (tx, mut rx) = mpsc::unbounded_channel::<TaskCheckpoint>();

        let writer = {
            let store = self.store.clone();
            let task_id = task_id.clone();
            let owner = self.owner.clone();
            let lease_lost = lease_lost.clone();
            let cancel_seen = cancel_seen.clone();
            let controls = self.controls.clone();
            tokio::spawn(async move {
                while let Some(checkpoint) = rx.recv().await {
                    match store.checkpoint(&task_id, &owner, epoch, &checkpoint).await {
                        Ok(LeaseCheck::Alive {
                            cancel_requested: false,
                        }) => {}
                        Ok(LeaseCheck::Alive {
                            cancel_requested: true,
                        }) => {
                            // A5: the checkpoint row carries the foreign flag;
                            // abort the live session cooperatively.
                            cancel_seen.store(true, Ordering::SeqCst);
                            controls.cancel(&task_id).await;
                            tracing::info!(
                                target: "task_cancel_requested",
                                task = %task_id,
                                "task checkpoint observed a cancel request"
                            );
                            break;
                        }
                        Ok(LeaseCheck::Fenced) => {
                            lease_lost.store(true, Ordering::SeqCst);
                            tracing::warn!(
                                target: "task_heartbeat_lost",
                                task = %task_id,
                                "task checkpoint skipped: lease lost"
                            );
                            break;
                        }
                        Err(err) => {
                            tracing::warn!("TaskStore: checkpoint failed for {task_id}: {err}")
                        }
                    }
                }
            })
        };

        let heartbeat_stop = CancellationToken::new();
        let heartbeat = {
            let store = self.store.clone();
            let task_id = task_id.clone();
            let owner = self.owner.clone();
            let lease_lost = lease_lost.clone();
            let cancel_seen = cancel_seen.clone();
            let controls = self.controls.clone();
            let stop = heartbeat_stop.clone();
            let interval = Duration::from_secs(self.policy.heartbeat_secs());
            let policy = self.policy;
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        _ = ticker.tick() => {
                            match store.heartbeat(&task_id, &owner, &policy, epoch).await {
                                Ok(LeaseCheck::Alive { cancel_requested: false }) => {}
                                Ok(LeaseCheck::Alive { cancel_requested: true }) => {
                                    // A5: the owner observes the flag here and
                                    // aborts the session; the row stays running
                                    // until this runner finishes it terminally.
                                    cancel_seen.store(true, Ordering::SeqCst);
                                    controls.cancel(&task_id).await;
                                    tracing::info!(
                                        target: "task_cancel_requested",
                                        task = %task_id,
                                        "task heartbeat observed a cancel request"
                                    );
                                    break;
                                }
                                Ok(LeaseCheck::Fenced) => {
                                    lease_lost.store(true, Ordering::SeqCst);
                                    tracing::warn!(
                                        target: "task_heartbeat_lost",
                                        task = %task_id,
                                        "task_heartbeat_lost"
                                    );
                                    break;
                                }
                                Err(err) => tracing::warn!(
                                    "TaskStore: heartbeat failed for {task_id}: {err}"
                                ),
                            }
                        }
                    }
                }
            })
        };

        let checkpoint = RunnerCheckpoint {
            task_id: task_id.clone(),
            cap,
            base_summaries: initial_summaries,
            state: state.clone(),
            span_stats: span_stats.clone(),
            tx,
            lease_lost: lease_lost.clone(),
            cancel_requested: cancel_seen.clone(),
            shutdown: self.shutdown.clone(),
        };
        let result = pass.run(&params, Some(&checkpoint)).await;
        drop(checkpoint);
        crate::telemetry::record_pass_stats(&tracing::Span::current(), &span_stats.lock().unwrap());
        let _ = writer.await;
        heartbeat_stop.cancel();
        let _ = heartbeat.await;

        let final_checkpoint = state.lock().unwrap().clone();
        let lease_lost = lease_lost.load(Ordering::SeqCst);
        let cancel_seen = cancel_seen.load(Ordering::SeqCst);
        if self.shutdown.is_cancelled() || lease_lost {
            // WQ-8 A5: a task whose cancellation was requested is never
            // requeued — the next boot would otherwise re-dispatch it. The
            // final read catches a request that landed after the last
            // heartbeat/checkpoint.
            let pending_cancel = cancel_seen
                || self
                    .store
                    .get(&task_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|row| row.cancel_requested);
            if pending_cancel && !lease_lost {
                tracing::info!(
                    target: "task_cancelled",
                    task = %task_id,
                    "task cancelled while shutting down; not requeued"
                );
                return self
                    .finish_terminal(
                        &task_id,
                        epoch,
                        TaskStatus::Cancelled,
                        Some(TASK_CANCELLED_ERROR),
                        &final_checkpoint,
                    )
                    .await;
            }
            match self.store.requeue(&task_id, &self.owner, epoch).await {
                Ok(true) => {
                    tracing::info!(target: "task_requeued", task = %task_id, "task_requeued");
                    self.notify(&task_id);
                    return Ok(TaskRunOutcome::Requeued { task_id });
                }
                Ok(false) => {
                    let reason = fencing_error(
                        &task_id,
                        epoch,
                        self.store.get(&task_id).await.ok().flatten().as_ref(),
                    );
                    tracing::warn!(target: "task_lease_lost", task = %task_id, %reason, "task_lease_lost");
                    return Ok(TaskRunOutcome::LeaseLost { task_id, reason });
                }
                Err(err) => {
                    tracing::warn!("TaskStore: requeue failed for {task_id}: {err}");
                    return Ok(TaskRunOutcome::Requeued { task_id });
                }
            }
        }

        // WQ-8 R6/A5: an operator cancel (local token or the durable flag the
        // heartbeat observed) is a terminal `cancelled`, never a failure.
        let cancelled = cancel_seen
            || (result.is_err()
                && (self.controls.is_cancelled(&task_id)
                    || result
                        .as_ref()
                        .err()
                        .is_some_and(|err| err.starts_with(TASK_CANCELLED_PREFIX))));
        if cancelled {
            // A cancelled row always carries the canonical `cancelled` marker,
            // even when the pass failed through the approval/denial path.
            let error = match &result {
                Ok(()) => TASK_CANCELLED_ERROR.to_string(),
                Err(err) if err.starts_with(TASK_CANCELLED_PREFIX) => bounded_error(err),
                Err(err) => format!("{TASK_CANCELLED_PREFIX} {}", bounded_error(err)),
            };
            return self
                .finish_terminal(
                    &task_id,
                    epoch,
                    TaskStatus::Cancelled,
                    Some(&error),
                    &final_checkpoint,
                )
                .await;
        }

        let (terminal, error) = match &result {
            Ok(()) => (TaskStatus::Completed, None),
            Err(err) => (TaskStatus::Failed, Some(bounded_error(err))),
        };
        self.finish_terminal(
            &task_id,
            epoch,
            terminal,
            error.as_deref(),
            &final_checkpoint,
        )
        .await
    }

    /// Writes the terminal row and maps it to the runner outcome. A fenced
    /// write (another process took the lease) becomes `LeaseLost` with an
    /// actionable reason instead of a silent success.
    async fn finish_terminal(
        &self,
        task_id: &str,
        epoch: i64,
        terminal: TaskStatus,
        error: Option<&str>,
        checkpoint: &TaskCheckpoint,
    ) -> Result<TaskRunOutcome, String> {
        match self
            .store
            .finish(task_id, &self.owner, epoch, terminal, error, checkpoint)
            .await
        {
            Ok(true) => {
                self.notify(task_id);
                match terminal {
                    TaskStatus::Completed => tracing::info!(
                        target: "task_completed",
                        task = %task_id,
                        status = terminal.as_str(),
                        "task_completed"
                    ),
                    TaskStatus::Cancelled => tracing::info!(
                        target: "task_cancelled",
                        task = %task_id,
                        "task_cancelled"
                    ),
                    _ => tracing::warn!(
                        target: "task_failed",
                        task = %task_id,
                        status = terminal.as_str(),
                        "task_failed"
                    ),
                }
                Ok(match terminal {
                    TaskStatus::Completed => TaskRunOutcome::Completed {
                        task_id: task_id.to_string(),
                    },
                    TaskStatus::Cancelled => TaskRunOutcome::Cancelled {
                        task_id: task_id.to_string(),
                    },
                    _ => TaskRunOutcome::Failed {
                        task_id: task_id.to_string(),
                        error: error.unwrap_or_default().to_string(),
                    },
                })
            }
            Ok(false) => {
                let reason = fencing_error(
                    task_id,
                    epoch,
                    self.store.get(task_id).await.ok().flatten().as_ref(),
                );
                tracing::warn!(target: "task_lease_lost", task = %task_id, %reason, "task_lease_lost");
                Ok(TaskRunOutcome::LeaseLost {
                    task_id: task_id.to_string(),
                    reason,
                })
            }
            Err(err) => {
                tracing::warn!("TaskStore: finish failed for {task_id}: {err}");
                Ok(match terminal {
                    TaskStatus::Completed => TaskRunOutcome::Completed {
                        task_id: task_id.to_string(),
                    },
                    TaskStatus::Cancelled => TaskRunOutcome::Cancelled {
                        task_id: task_id.to_string(),
                    },
                    _ => TaskRunOutcome::Failed {
                        task_id: task_id.to_string(),
                        error: error.unwrap_or_default().to_string(),
                    },
                })
            }
        }
    }

    async fn run_degraded(
        &self,
        pass: &dyn TaskPass,
        params: &TaskParams,
        reason: String,
        project: &str,
    ) -> Result<TaskRunOutcome, String> {
        let span = crate::telemetry::active_memory_consolidate_span(project);
        // F17: without a task row there is no `RunnerCheckpoint`; a stats-only
        // checkpoint still fills ibis.items/ibis.summaries/… on the span.
        let stats = StatsCheckpoint::new();
        let result = pass
            .run(params, Some(&stats))
            .instrument(span.clone())
            .await;
        crate::telemetry::record_pass_stats(&span, &stats.snapshot());
        match result {
            Ok(()) => {
                crate::telemetry::record_pass_outcome(
                    &span,
                    crate::telemetry::PassOutcome::Completed,
                );
                Ok(TaskRunOutcome::Degraded { reason })
            }
            Err(err) => {
                crate::telemetry::record_pass_outcome(&span, crate::telemetry::PassOutcome::Failed);
                Err(err)
            }
        }
    }
}

/// Maps the runner's terminal outcome onto the bounded `ibis.outcome` values.
fn record_task_outcome(span: &tracing::Span, result: &Result<TaskRunOutcome, String>) {
    use crate::telemetry::PassOutcome;
    let outcome = match result {
        Ok(TaskRunOutcome::Completed { .. }) | Ok(TaskRunOutcome::Degraded { .. }) => {
            PassOutcome::Completed
        }
        Ok(TaskRunOutcome::Requeued { .. }) => PassOutcome::Requeued,
        Ok(TaskRunOutcome::Cancelled { .. })
        | Ok(TaskRunOutcome::Failed { .. })
        | Ok(TaskRunOutcome::LeaseLost { .. }) => PassOutcome::Failed,
        // `AlreadyRunning` never reaches an instrumented pass.
        Ok(TaskRunOutcome::AlreadyRunning { .. }) => PassOutcome::Completed,
        Err(_) => PassOutcome::Failed,
    };
    crate::telemetry::record_pass_outcome(span, outcome);
}

/// Sync checkpoint seam backed by an unbounded writer channel: `item_done`
/// never blocks the pass, and the runner awaits the writer before finishing.
struct RunnerCheckpoint {
    task_id: String,
    cap: usize,
    /// Summaries already spent by previous attempts (the resume budget base).
    base_summaries: u64,
    state: Arc<Mutex<TaskCheckpoint>>,
    span_stats: Arc<Mutex<crate::telemetry::PassStats>>,
    tx: mpsc::UnboundedSender<TaskCheckpoint>,
    lease_lost: Arc<AtomicBool>,
    /// WQ-8 A5: a foreign `cancel_requested` observed by the heartbeat or the
    /// checkpoint writer stops the pass at the next item boundary.
    cancel_requested: Arc<AtomicBool>,
    shutdown: CancellationToken,
}

impl RunnerCheckpoint {
    fn snapshot(&self) -> TaskCheckpoint {
        self.state.lock().unwrap().clone()
    }

    fn send(&self) {
        let _ = self.tx.send(self.snapshot());
    }
}

impl PassCheckpoint for RunnerCheckpoint {
    fn should_continue(&self) -> bool {
        !self.lease_lost.load(Ordering::SeqCst)
            && !self.cancel_requested.load(Ordering::SeqCst)
            && !self.shutdown.is_cancelled()
    }

    fn item_done(&self, item_id: &str, outcome: &str, items_total: usize) {
        {
            let mut stats = self.span_stats.lock().unwrap();
            stats.items = stats.items.saturating_add(1);
        }
        {
            let mut state = self.state.lock().unwrap();
            state.last_item_id = Some(item_id.to_string());
            state.items_done = state.items_done.saturating_add(1);
            state.items_total = (items_total as u64).max(state.items_done);
        }
        self.send();
        tracing::debug!(
            target: "task_checkpoint",
            task = %self.task_id,
            item = %item_id,
            outcome,
            "task_checkpoint"
        );
    }

    fn items_total(&self, total: usize) {
        {
            let mut state = self.state.lock().unwrap();
            state.items_total = (total as u64).max(state.items_done);
        }
        self.send();
    }

    fn scope_done(&self, report: &ibis_optimization::ObservationPassReport) {
        {
            // `observations_pass` hands the same cumulative report to every
            // scope: assign, never add (addition would triangle the totals).
            let mut stats = self.span_stats.lock().unwrap();
            stats.summaries = report.summarized as u64;
            stats.deferred = report.deferred as u64;
            stats.fallbacks = report.fallbacks as u64;
            stats.failed = report.failed as u64;
        }
        {
            let mut state = self.state.lock().unwrap();
            state.summaries_used = self.base_summaries.saturating_add(report.summarized as u64);
            state.scopes_done = state.scopes_done.saturating_add(1);
            state.scopes_total = (report.scopes as u64).max(state.scopes_done);
        }
        self.send();
    }

    fn remaining_summaries(&self) -> Option<usize> {
        let used = self.state.lock().unwrap().summaries_used as usize;
        Some(remaining_summaries(self.cap, used))
    }

    fn agent_checkpoint(&self) -> Option<AgentCheckpoint> {
        self.state.lock().unwrap().agent.clone()
    }

    fn agent_progress(&self, checkpoint: AgentCheckpoint) {
        self.state.lock().unwrap().agent = Some(checkpoint);
        self.send();
    }
}

/// Normalizes any accepted task-id form (`hex`, `task:hex`, `task:⟨hex⟩`) to
/// the plain `task:hex` key the runner and the control registry use.
fn plain_task_id(task_id: &str) -> Result<String, String> {
    let record = task_record_id(task_id).map_err(|e| e.to_string())?;
    let key = record
        .trim_start_matches("task:")
        .trim_matches(|c| c == '\u{27e8}' || c == '\u{27e9}');
    Ok(format!("task:{key}"))
}

fn bounded_error(error: &str) -> String {
    let bytes = error.as_bytes();
    if bytes.len() <= 2048 {
        return error.to_string();
    }
    String::from_utf8_lossy(&bytes[..2048]).into_owned()
}

/// Actionable fencing message: says who owns the task now, so an operator can
/// see why this process's terminal write was refused (A5: a takeover must not
/// let a stale owner finish).
fn fencing_error(task_id: &str, epoch: i64, row: Option<&TaskRow>) -> String {
    match row {
        Some(row) => format!(
            "task `{task_id}` is fenced: this runner holds epoch {epoch}, but the row is now \
             owned by `{}` (epoch {}, status `{}`); the takeover accepted another writer, so \
             this pass must stop",
            row.lease_owner.as_deref().unwrap_or("<none>"),
            row.lease_epoch,
            row.status
        ),
        None => format!(
            "task `{task_id}` is fenced: the row no longer exists (deleted or pruned) and \
             epoch {epoch} cannot be written"
        ),
    }
}

/// F17: stats-only observer for the degraded/no-store passes. It fills the
/// same [`crate::telemetry::PassStats`] the leased runner reports without
/// changing pass semantics: `should_continue` is always true and
/// `remaining_summaries` stays `None`, so the pass keeps its per-config cap
/// exactly as with no checkpoint at all.
pub(crate) struct StatsCheckpoint {
    stats: Mutex<crate::telemetry::PassStats>,
}

impl StatsCheckpoint {
    pub(crate) fn new() -> Self {
        StatsCheckpoint {
            stats: Mutex::new(crate::telemetry::PassStats::default()),
        }
    }

    pub(crate) fn snapshot(&self) -> crate::telemetry::PassStats {
        *self.stats.lock().unwrap()
    }
}

impl PassCheckpoint for StatsCheckpoint {
    fn should_continue(&self) -> bool {
        true
    }

    fn item_done(&self, _item_id: &str, _outcome: &str, _items_total: usize) {
        let mut stats = self.stats.lock().unwrap();
        stats.items = stats.items.saturating_add(1);
    }

    fn scope_done(&self, report: &ibis_optimization::ObservationPassReport) {
        // Same cumulative-report rule as `RunnerCheckpoint::scope_done`:
        // assign, never add.
        let mut stats = self.stats.lock().unwrap();
        stats.summaries = report.summarized as u64;
        stats.deferred = report.deferred as u64;
        stats.fallbacks = report.fallbacks as u64;
        stats.failed = report.failed as u64;
    }

    fn remaining_summaries(&self) -> Option<usize> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;

    use surrealdb::types::RecordIdKey;

    use ibis_optimization::ObservationPassReport;

    fn task_row(id: &str, status: TaskStatus, active_key: Option<&str>) -> TaskRow {
        let now = Datetime::from(chrono::Utc::now());
        TaskRow {
            id: RecordId {
                table: "task".into(),
                key: RecordIdKey::String(id.to_string()),
            },
            kind: TASK_KIND_MEMORY_CONSOLIDATE.into(),
            status: status.as_str().into(),
            project: Some("proj".into()),
            params: Some(TaskParams {
                max_items: 20,
                max_llm_summaries: 10,
                mode: TASK_KIND_MEMORY_CONSOLIDATE.into(),
                agent: None,
                momentum_acc: None,
                cluster_id: None,
                invariant_id: None,
                similarity_min: None,
                decision_subject: None,
                decision_reason: None,
                decision_policy: None,
                decision_evidence: None,
            }),
            checkpoint: Some(TaskCheckpoint::default()),
            active_key: active_key.map(str::to_string),
            lease_owner: None,
            lease_epoch: 0,
            lease_expires_at: None,
            claims: 0,
            recoveries: 0,
            cancel_requested: false,
            error: None,
            requested_by: Some("test".into()),
            created_at: now,
            updated_at: now,
            claimed_at: None,
            finished_at: None,
        }
    }

    #[derive(Default)]
    struct FakeTaskStore {
        rows: Mutex<HashMap<String, TaskRow>>,
        calls: Mutex<Vec<String>>,
        fail: AtomicBool,
    }

    impl FakeTaskStore {
        fn insert(&self, row: TaskRow) {
            let key = record_id_to_plain(&row.id);
            self.rows.lock().unwrap().insert(key, row);
        }

        fn find_active(&self, key: &str) -> Option<TaskRow> {
            self.rows
                .lock()
                .unwrap()
                .values()
                .find(|row| row.active_key.as_deref() == Some(key))
                .cloned()
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn record(&self, call: &str) {
            self.calls.lock().unwrap().push(call.to_string());
        }
    }

    #[async_trait]
    impl TaskStore for FakeTaskStore {
        async fn create_or_get(&self, task: NewTask) -> Result<CreateOutcome, String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("store down".into());
            }
            if let Some(row) = self.find_active(&task.active_key) {
                self.record("create_existing");
                return Ok(CreateOutcome::Existing(row));
            }
            let id = new_task_id();
            let mut row = task_row(&id, TaskStatus::Queued, Some(&task.active_key));
            row.project = Some(task.project.clone());
            row.params = Some(task.params.clone());
            row.requested_by = Some(task.actor.clone());
            self.insert(row.clone());
            self.record("create");
            Ok(CreateOutcome::Created(row))
        }

        async fn claim(
            &self,
            task_id: &str,
            owner: &str,
            policy: &TaskPolicy,
        ) -> Result<Option<TaskRow>, String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("store down".into());
            }
            let now = chrono::Utc::now();
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows.get_mut(task_id) else {
                return Ok(None);
            };
            let live = row.status == "running"
                && row
                    .lease_expires_at
                    .map(|expires| expires.into_inner() > now)
                    .unwrap_or(false);
            if live {
                return Ok(None);
            }
            row.status = "running".into();
            row.lease_owner = Some(owner.to_string());
            row.lease_epoch += 1;
            row.lease_expires_at = Some(Datetime::from(
                now + chrono::Duration::seconds(policy.lease_secs() as i64),
            ));
            row.claims += 1;
            let claimed = row.clone();
            drop(rows);
            self.record("claim");
            Ok(Some(claimed))
        }

        async fn heartbeat(
            &self,
            task_id: &str,
            owner: &str,
            policy: &TaskPolicy,
            epoch: i64,
        ) -> Result<LeaseCheck, String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("store down".into());
            }
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows.get_mut(task_id) else {
                return Ok(LeaseCheck::Fenced);
            };
            if row.lease_owner.as_deref() != Some(owner)
                || row.lease_epoch != epoch
                || row.status != "running"
            {
                return Ok(LeaseCheck::Fenced);
            }
            row.lease_expires_at = Some(Datetime::from(
                chrono::Utc::now() + chrono::Duration::seconds(policy.lease_secs() as i64),
            ));
            let cancel_requested = row.cancel_requested;
            drop(rows);
            self.record("heartbeat");
            Ok(LeaseCheck::Alive { cancel_requested })
        }

        async fn checkpoint(
            &self,
            task_id: &str,
            owner: &str,
            epoch: i64,
            checkpoint: &TaskCheckpoint,
        ) -> Result<LeaseCheck, String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("store down".into());
            }
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows.get_mut(task_id) else {
                return Ok(LeaseCheck::Fenced);
            };
            if row.lease_owner.as_deref() != Some(owner)
                || row.lease_epoch != epoch
                || row.status != "running"
            {
                return Ok(LeaseCheck::Fenced);
            }
            row.checkpoint = Some(checkpoint.clone());
            let cancel_requested = row.cancel_requested;
            drop(rows);
            self.record("checkpoint");
            Ok(LeaseCheck::Alive { cancel_requested })
        }

        async fn finish(
            &self,
            task_id: &str,
            owner: &str,
            epoch: i64,
            terminal: TaskStatus,
            error: Option<&str>,
            checkpoint: &TaskCheckpoint,
        ) -> Result<bool, String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("store down".into());
            }
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows.get_mut(task_id) else {
                return Ok(false);
            };
            if row.lease_owner.as_deref() != Some(owner)
                || row.lease_epoch != epoch
                || row.status != "running"
            {
                return Ok(false);
            }
            row.status = terminal.as_str().into();
            row.active_key = None;
            row.error = error.map(str::to_string);
            row.checkpoint = Some(checkpoint.clone());
            row.finished_at = Some(Datetime::from(chrono::Utc::now()));
            drop(rows);
            self.record("finish");
            Ok(true)
        }

        async fn requeue(&self, task_id: &str, owner: &str, epoch: i64) -> Result<bool, String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("store down".into());
            }
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows.get_mut(task_id) else {
                return Ok(false);
            };
            if row.lease_owner.as_deref() != Some(owner)
                || row.lease_epoch != epoch
                || row.status != "running"
            {
                return Ok(false);
            }
            row.status = "queued".into();
            row.lease_owner = None;
            row.lease_expires_at = None;
            drop(rows);
            self.record("requeue");
            Ok(true)
        }

        async fn cancel_queued(&self, task_id: &str) -> Result<bool, String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("store down".into());
            }
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows.get_mut(task_id) else {
                return Ok(false);
            };
            if row.status != "queued" {
                return Ok(false);
            }
            row.status = TaskStatus::Cancelled.as_str().into();
            row.error = Some(ibis_optimization::tasks::TASK_CANCELLED_ERROR.to_string());
            row.active_key = None;
            row.finished_at = Some(Datetime::from(chrono::Utc::now()));
            drop(rows);
            self.record("cancel_queued");
            Ok(true)
        }

        async fn request_cancel(&self, task_id: &str) -> Result<bool, String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("store down".into());
            }
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows.get_mut(task_id) else {
                return Ok(false);
            };
            if row.status != "running" {
                return Ok(false);
            }
            row.cancel_requested = true;
            drop(rows);
            self.record("request_cancel");
            Ok(true)
        }

        async fn recover_expired(&self, _max_recoveries: u32) -> Result<RecoveryReport, String> {
            Ok(RecoveryReport::default())
        }

        async fn prune(&self, _retention_days: u64) -> Result<usize, String> {
            Ok(0)
        }

        async fn get(&self, task_id: &str) -> Result<Option<TaskRow>, String> {
            Ok(self.rows.lock().unwrap().get(task_id).cloned())
        }

        async fn active(&self) -> Result<Vec<TaskRow>, String> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .values()
                .filter(|row| row.status == "queued" || row.status == "running")
                .cloned()
                .collect())
        }
    }

    struct FakePass {
        result: Result<(), String>,
        calls: AtomicUsize,
        remaining: AtomicUsize,
    }

    #[derive(Default)]
    struct CountingEvents(AtomicUsize);

    impl TaskEvents for CountingEvents {
        fn task_changed(&self, _task_id: &str) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl FakePass {
        fn ok() -> Self {
            FakePass {
                result: Ok(()),
                calls: AtomicUsize::new(0),
                remaining: AtomicUsize::new(usize::MAX),
            }
        }

        fn err(message: &str) -> Self {
            FakePass {
                result: Err(message.to_string()),
                calls: AtomicUsize::new(0),
                remaining: AtomicUsize::new(usize::MAX),
            }
        }
    }

    impl TaskPass for FakePass {
        fn run<'a>(
            &'a self,
            params: &'a TaskParams,
            checkpoint: Option<&'a dyn PassCheckpoint>,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let _ = params.max_items;
                if let Some(cp) = checkpoint {
                    cp.items_total(2);
                    cp.item_done("item-1", "ok", 2);
                    cp.item_done("item-2", "noise", 2);
                    cp.scope_done(&ObservationPassReport {
                        scopes: 1,
                        summarized: 1,
                        ..Default::default()
                    });
                    self.remaining.store(
                        cp.remaining_summaries().unwrap_or(usize::MAX),
                        Ordering::SeqCst,
                    );
                }
                self.result.clone()
            })
        }
    }

    fn runner(store: Arc<FakeTaskStore>, shutdown: CancellationToken) -> TaskRunner {
        TaskRunner::new(store, TaskPolicy::new(30, 10, 3, 30), shutdown)
    }

    #[tokio::test]
    async fn creates_and_claims_one_task() {
        let store = Arc::new(FakeTaskStore::default());
        let runner = runner(store.clone(), CancellationToken::new());
        let pass = FakePass::ok();
        let outcome = runner
            .run_task(
                NewTask::memory_consolidate("Proj", 20, 10, "test").unwrap(),
                &pass,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, TaskRunOutcome::Completed { .. }));
        let calls = store.calls();
        assert!(calls.iter().any(|call| call == "create"));
        assert!(calls.iter().any(|call| call == "claim"));
        assert!(calls.iter().any(|call| call == "finish"));
        assert_eq!(
            calls.iter().filter(|call| *call == "checkpoint").count(),
            4,
            "items_total + two items + one scope checkpoint"
        );
    }

    /// F6: the explicit tool snapshots its safe bar in the task params; the
    /// daemon loop leaves the field empty and keeps `dup_similarity_min`.
    #[test]
    fn memory_consolidate_envelope_snapshots_the_safe_bar() {
        let explicit =
            NewTask::memory_consolidate_with_similarity("Proj", 20, 10, "test", Some(0.9))
                .expect("envelope");
        assert_eq!(explicit.kind, TASK_KIND_MEMORY_CONSOLIDATE);
        assert_eq!(explicit.project, "Proj");
        assert_eq!(explicit.params.similarity_min, Some(0.9));

        let daemon = NewTask::memory_consolidate("Proj", 20, 10, "test").expect("envelope");
        assert_eq!(daemon.params.similarity_min, None);
    }

    #[test]
    fn memory_reflect_envelope_carries_the_cluster_and_invariant() {
        let task = NewTask::memory_reflect(
            "Proj",
            "memory_cluster:⟨abc123⟩",
            Some("memory:⟨slow1⟩"),
            Some(0.82),
            "test",
        )
        .expect("envelope");
        assert_eq!(task.kind, TASK_KIND_MEMORY_REFLECT);
        assert_eq!(task.project, "Proj");
        assert_eq!(task.active_key, "memory_reflect:memory_cluster:⟨abc123⟩");
        let params = task.params;
        assert_eq!(
            params.cluster_id.as_deref(),
            Some("memory_cluster:⟨abc123⟩")
        );
        assert_eq!(params.invariant_id.as_deref(), Some("memory:⟨slow1⟩"));
        assert_eq!(params.momentum_acc, Some(0.82));
        assert_eq!(params.mode, TASK_KIND_MEMORY_REFLECT);
        assert_eq!(params.max_items, 1);

        let no_invariant =
            NewTask::memory_reflect("proj", "memory_cluster:⟨c2⟩", Some("  "), None, "test")
                .expect("envelope");
        assert_eq!(no_invariant.params.invariant_id, None);
        assert!(NewTask::memory_reflect("proj", "  ", None, None, "test").is_err());
    }

    /// WQ-13 B5: the identity envelope is a `memory_reflect` with
    /// `cluster_id = None` and the additive `decision_*` params; the cluster
    /// envelope serializes without them (byte-identical pre-B5 shape).
    #[test]
    fn identity_reflection_envelope_is_distinct_and_keeps_the_cluster_path_identical() {
        let cluster = NewTask::memory_reflect(
            "Proj",
            "memory_cluster:⟨abc123⟩",
            Some("memory:⟨slow1⟩"),
            Some(0.82),
            "test",
        )
        .expect("cluster envelope");
        let cluster_json = serde_json::to_value(&cluster.params).expect("cluster json");
        for key in [
            "decision_subject",
            "decision_reason",
            "decision_policy",
            "decision_evidence",
        ] {
            assert!(
                cluster_json.get(key).is_none(),
                "the cluster params must not grow {key}: {cluster_json}"
            );
        }

        let identity = NewTask::identity_reflection(
            "repo:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩",
            "github.com/acme/ibis",
            "the remote is not in remote_history",
            "task",
            "{\"candidate\":\"repo:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩\"}",
            "repo_identity",
        )
        .expect("identity envelope");
        assert_eq!(identity.kind, TASK_KIND_MEMORY_REFLECT);
        assert_eq!(identity.project, "repo:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩");
        assert_eq!(
            identity.active_key,
            "memory_reflect:identity:github.com/acme/ibis"
        );
        assert_ne!(identity.active_key, cluster.active_key);
        assert!(identity.params.cluster_id.is_none());
        assert_eq!(
            identity.params.decision_subject.as_deref(),
            Some("github.com/acme/ibis")
        );
        assert_eq!(identity.params.decision_policy.as_deref(), Some("task"));
        assert!(identity
            .params
            .decision_evidence
            .as_deref()
            .unwrap_or_default()
            .contains("candidate"));
        assert!(NewTask::identity_reflection("proj", "  ", "r", "task", "{}", "test").is_err());
    }

    /// WQ-13 C2: the promotion abstention is a `memory_reflect` decision task
    /// with `cluster_id = None`, the `promotion:<memory-id>` subject and a
    /// per-memory `active_key`; it never collides with the cluster or identity
    /// keys and rejects an empty repo/memory.
    #[test]
    fn promotion_reflection_is_a_memory_reflect_decision_envelope() {
        let promotion = NewTask::promotion_reflection(
            "repo:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩",
            "memory:⟨m1⟩",
            "the invariance score clears the threshold but the confidence does not",
            "{\"gate\":\"low_confidence\"}",
            "promotion_pass",
        )
        .expect("promotion envelope");
        assert_eq!(promotion.kind, TASK_KIND_MEMORY_REFLECT);
        assert_eq!(promotion.project, "repo:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩");
        assert_eq!(promotion.active_key, "memory_reflect:promotion:memory:⟨m1⟩");
        assert!(promotion.params.cluster_id.is_none());
        assert_eq!(
            promotion.params.decision_subject.as_deref(),
            Some("promotion:memory:⟨m1⟩")
        );
        assert_eq!(promotion.params.decision_policy.as_deref(), Some("task"));
        assert_eq!(
            promotion.params.decision_evidence.as_deref(),
            Some("{\"gate\":\"low_confidence\"}")
        );
        assert!(promotion
            .params
            .decision_reason
            .as_deref()
            .unwrap_or_default()
            .contains("confidence"));
        assert!(NewTask::promotion_reflection("proj", "  ", "r", "{}", "test").is_err());
        assert!(NewTask::promotion_reflection("  ", "memory:⟨m1⟩", "r", "{}", "test").is_err());
    }

    /// WQ-13 C4: the cross-scope conflict task is a `memory_reflect` decision
    /// envelope with `cluster_id = None`, the scope as the project, the
    /// `conflict:<scope>:<key>` subject and the per-conflict active key.
    #[test]
    fn conflict_reflection_is_a_memory_reflect_decision_envelope() {
        let conflict = NewTask::conflict_reflection(
            "scope:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩",
            "use postgres",
            "2 claims share the key; one authority proposes a winner",
            "{\"scope\":\"scope:⟨s⟩\"}",
            "conflict_detection",
        )
        .expect("conflict envelope");
        assert_eq!(conflict.kind, TASK_KIND_MEMORY_REFLECT);
        assert_eq!(conflict.project, "scope:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩");
        assert_eq!(
            conflict.active_key,
            "memory_reflect:conflict:scope:⟨01arz3ndektsv4rrffq69g5fav⟩:use postgres"
        );
        assert!(conflict.params.cluster_id.is_none());
        assert_eq!(
            conflict.params.decision_subject.as_deref(),
            Some("conflict:scope:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩:use postgres")
        );
        assert_eq!(conflict.params.decision_policy.as_deref(), Some("task"));
        assert_eq!(
            conflict.params.decision_evidence.as_deref(),
            Some("{\"scope\":\"scope:⟨s⟩\"}")
        );
        assert!(conflict
            .params
            .decision_reason
            .as_deref()
            .unwrap_or_default()
            .contains("authority"));
        assert!(NewTask::conflict_reflection("  ", "key", "r", "{}", "test").is_err());
        assert!(NewTask::conflict_reflection("scope:⟨s⟩", "  ", "r", "{}", "test").is_err());
    }

    #[tokio::test]
    async fn reflections_are_ordered_by_momentum_then_age() {
        let store = Arc::new(FakeTaskStore::default());
        for (id, momentum, age_secs) in [("a", 0.2, 3i64), ("b", 0.9, 2), ("c", 0.5, 1)] {
            let mut row = task_row(
                id,
                TaskStatus::Queued,
                Some(&format!("memory_reflect:{id}")),
            );
            row.kind = TASK_KIND_MEMORY_REFLECT.into();
            row.params = Some(TaskParams {
                max_items: 1,
                max_llm_summaries: 0,
                mode: TASK_KIND_MEMORY_REFLECT.into(),
                agent: None,
                momentum_acc: Some(momentum),
                cluster_id: Some(format!("memory_cluster:⟨{id}⟩")),
                invariant_id: None,
                similarity_min: None,
                decision_subject: None,
                decision_reason: None,
                decision_policy: None,
                decision_evidence: None,
            });
            row.created_at =
                Datetime::from(chrono::Utc::now() - chrono::Duration::seconds(age_secs));
            store.insert(row);
        }
        // A consolidation task is not a reflection.
        store.insert(task_row(
            "d",
            TaskStatus::Queued,
            Some("memory_consolidate:proj"),
        ));
        // WQ-13 B5: an identity `memory_reflect` (cluster_id = None) is the
        // recorded abstention; the cluster pass must skip it.
        let mut identity = task_row(
            "e",
            TaskStatus::Queued,
            Some("memory_reflect:identity:github.com/acme/ibis"),
        );
        identity.kind = TASK_KIND_MEMORY_REFLECT.into();
        identity.params = Some(TaskParams {
            max_items: 1,
            max_llm_summaries: 0,
            mode: TASK_KIND_MEMORY_REFLECT.into(),
            agent: None,
            momentum_acc: Some(9.9),
            cluster_id: None,
            invariant_id: None,
            similarity_min: None,
            decision_subject: Some("github.com/acme/ibis".into()),
            decision_reason: Some("ambiguous".into()),
            decision_policy: Some("task".into()),
            decision_evidence: Some("{}".into()),
        });
        store.insert(identity);
        let rows = store
            .active_reflections()
            .await
            .expect("active reflections");
        assert_eq!(
            rows.len(),
            3,
            "the identity task must stay queued for resolution, never enter the cluster pass"
        );
        let order: Vec<String> = rows
            .iter()
            .filter_map(|row| {
                row.params
                    .as_ref()
                    .and_then(|params| params.cluster_id.clone())
            })
            .collect();
        assert_eq!(
            order,
            vec![
                "memory_cluster:⟨b⟩".to_string(),
                "memory_cluster:⟨c⟩".to_string(),
                "memory_cluster:⟨a⟩".to_string()
            ],
            "momentum DESC, created_at ASC"
        );
    }

    #[tokio::test]
    async fn enqueue_creates_without_claiming() {
        let store = Arc::new(FakeTaskStore::default());
        let runner = runner(store.clone(), CancellationToken::new());
        let task = NewTask::memory_reflect("proj", "memory_cluster:⟨c1⟩", None, None, "test")
            .expect("envelope");
        let outcome = runner.enqueue(task).await.expect("enqueue");
        assert!(matches!(outcome, CreateOutcome::Created(_)));
        let calls = store.calls();
        assert!(calls.iter().any(|call| call == "create"));
        assert!(
            !calls.iter().any(|call| call == "claim"),
            "T2.4 only enqueues: T2.5 claims and executes"
        );
    }

    #[tokio::test]
    async fn second_call_returns_already_running() {
        let store = Arc::new(FakeTaskStore::default());
        let mut row = task_row(
            "0123456789abcdef0123456789abcdef",
            TaskStatus::Running,
            Some("memory_consolidate:proj"),
        );
        row.lease_owner = Some("other".into());
        row.lease_epoch = 1;
        row.lease_expires_at = Some(Datetime::from(
            chrono::Utc::now() + chrono::Duration::seconds(60),
        ));
        store.insert(row);
        let runner = runner(store, CancellationToken::new());
        let pass = FakePass::ok();
        let outcome = runner
            .run_task(
                NewTask::memory_consolidate("proj", 20, 10, "test").unwrap(),
                &pass,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, TaskRunOutcome::AlreadyRunning { .. }));
        assert_eq!(pass.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn pass_failure_marks_failed_with_bounded_error() {
        let store = Arc::new(FakeTaskStore::default());
        let runner = runner(store.clone(), CancellationToken::new());
        let pass = FakePass::err(&"x".repeat(3000));
        let outcome = runner
            .run_task(
                NewTask::memory_consolidate("proj", 20, 10, "test").unwrap(),
                &pass,
            )
            .await
            .unwrap();
        let TaskRunOutcome::Failed { error, .. } = outcome else {
            panic!("expected failed outcome");
        };
        assert!(error.len() <= 2048);
        let row = store
            .rows
            .lock()
            .unwrap()
            .values()
            .next()
            .cloned()
            .expect("row");
        assert_eq!(row.status, "failed");
        assert_eq!(row.active_key, None);
    }

    #[tokio::test]
    async fn shutdown_requeues_without_counting_a_recovery() {
        let store = Arc::new(FakeTaskStore::default());
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let runner = runner(store.clone(), shutdown);
        let pass = FakePass::ok();
        let outcome = runner
            .run_task(
                NewTask::memory_consolidate("proj", 20, 10, "test").unwrap(),
                &pass,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, TaskRunOutcome::Requeued { .. }));
        let row = store
            .rows
            .lock()
            .unwrap()
            .values()
            .next()
            .cloned()
            .expect("row");
        assert_eq!(row.status, "queued");
        assert_eq!(row.recoveries, 0);
        assert_eq!(row.active_key.as_deref(), Some("memory_consolidate:proj"));
    }

    #[tokio::test]
    async fn remaining_summaries_uses_the_persisted_budget() {
        let store = Arc::new(FakeTaskStore::default());
        let mut row = task_row(
            "0123456789abcdef0123456789abcdef",
            TaskStatus::Queued,
            Some("memory_consolidate:proj"),
        );
        row.checkpoint = Some(TaskCheckpoint {
            summaries_used: 10,
            ..Default::default()
        });
        store.insert(row);
        let runner = runner(store, CancellationToken::new());
        let pass = FakePass::ok();
        runner
            .run_task(
                NewTask::memory_consolidate("proj", 20, 10, "test").unwrap(),
                &pass,
            )
            .await
            .unwrap();
        assert_eq!(pass.remaining.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn store_error_is_fail_open() {
        let store = Arc::new(FakeTaskStore::default());
        store.fail.store(true, Ordering::SeqCst);
        let runner = runner(store, CancellationToken::new());
        let pass = FakePass::ok();
        let outcome = runner
            .run_task(
                NewTask::memory_consolidate("proj", 20, 10, "test").unwrap(),
                &pass,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, TaskRunOutcome::Degraded { .. }));
        assert_eq!(pass.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn events_fire_on_create_claim_and_finish() {
        let store = Arc::new(FakeTaskStore::default());
        let runner = runner(store, CancellationToken::new());
        let events = Arc::new(CountingEvents::default());
        runner.set_events(Some(events.clone()));
        let pass = FakePass::ok();
        runner
            .run_task(
                NewTask::memory_consolidate("proj", 20, 10, "test").unwrap(),
                &pass,
            )
            .await
            .unwrap();
        assert!(
            events.0.load(Ordering::SeqCst) >= 3,
            "create + claim + finish notify"
        );
    }

    #[test]
    fn lease_lost_stops_the_checkpoint() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let checkpoint = RunnerCheckpoint {
            task_id: "task".into(),
            cap: 10,
            base_summaries: 0,
            state: Arc::new(Mutex::new(TaskCheckpoint::default())),
            span_stats: Arc::new(Mutex::new(crate::telemetry::PassStats::default())),
            tx,
            lease_lost: Arc::new(AtomicBool::new(true)),
            cancel_requested: Arc::new(AtomicBool::new(false)),
            shutdown: CancellationToken::new(),
        };
        assert!(!checkpoint.should_continue());
    }

    /// `observations_pass` reports cumulative totals to every scope; the
    /// span stats must mirror the latest report, never sum it per scope.
    #[test]
    fn scope_done_assigns_cumulative_report() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let stats = Arc::new(Mutex::new(crate::telemetry::PassStats::default()));
        let checkpoint = RunnerCheckpoint {
            task_id: "task".into(),
            cap: 10,
            base_summaries: 0,
            state: Arc::new(Mutex::new(TaskCheckpoint::default())),
            span_stats: stats.clone(),
            tx,
            lease_lost: Arc::new(AtomicBool::new(false)),
            cancel_requested: Arc::new(AtomicBool::new(false)),
            shutdown: CancellationToken::new(),
        };
        checkpoint.scope_done(&ObservationPassReport {
            scopes: 2,
            summarized: 1,
            deferred: 2,
            fallbacks: 3,
            failed: 4,
            ..Default::default()
        });
        checkpoint.scope_done(&ObservationPassReport {
            scopes: 2,
            summarized: 5,
            deferred: 6,
            fallbacks: 7,
            failed: 8,
            ..Default::default()
        });
        let stats = *stats.lock().unwrap();
        assert_eq!(stats.summaries, 5);
        assert_eq!(stats.deferred, 6);
        assert_eq!(stats.fallbacks, 7);
        assert_eq!(stats.failed, 8);
    }

    /// F17: the stats-only checkpoint collected on the degraded/no-store
    /// passes must mirror the leased runner's numbers without changing pass
    /// semantics (always continue, no budget override).
    #[test]
    fn stats_checkpoint_collects_without_changing_semantics() {
        let checkpoint = StatsCheckpoint::new();
        assert!(checkpoint.should_continue());
        assert_eq!(checkpoint.remaining_summaries(), None);

        checkpoint.items_total(5);
        checkpoint.item_done("item-1", "ok", 5);
        checkpoint.item_done("item-2", "error", 5);
        checkpoint.scope_done(&ObservationPassReport {
            scopes: 2,
            summarized: 3,
            deferred: 1,
            fallbacks: 4,
            failed: 1,
            ..Default::default()
        });
        // Cumulative report: assigned, not summed.
        checkpoint.scope_done(&ObservationPassReport {
            scopes: 2,
            summarized: 3,
            deferred: 2,
            fallbacks: 4,
            failed: 1,
            ..Default::default()
        });

        let stats = checkpoint.snapshot();
        assert_eq!(stats.items, 2);
        assert_eq!(stats.summaries, 3);
        assert_eq!(stats.deferred, 2);
        assert_eq!(stats.fallbacks, 4);
        assert_eq!(stats.failed, 1);
    }

    /// WQ-8 S6: a cancelled pass is reported as `Cancelled` (not a generic
    /// failure) and the row carries the `cancelled` marker.
    #[tokio::test]
    async fn cancelled_pass_outcome_is_reported() {
        let store = Arc::new(FakeTaskStore::default());
        let runner = runner(store.clone(), CancellationToken::new());
        let pass = FakePass::err("cancelled: stopped by tasks/cancel");
        let outcome = runner
            .run_task(
                NewTask::memory_consolidate("proj", 20, 10, "test").unwrap(),
                &pass,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, TaskRunOutcome::Cancelled { .. }));
        let row = store
            .rows
            .lock()
            .unwrap()
            .values()
            .next()
            .cloned()
            .expect("row");
        // WQ-8 R6: a cancelled pass finishes with the native terminal status.
        assert_eq!(row.status, "cancelled");
        assert!(row
            .error
            .as_deref()
            .unwrap_or_default()
            .starts_with("cancelled"));
    }

    /// A queued task cancelled before it is claimed is terminal immediately
    /// and releases the active slot.
    #[tokio::test]
    async fn cancel_queued_task_is_terminal_and_releases_the_slot() {
        let store = Arc::new(FakeTaskStore::default());
        let mut row = task_row(
            "0123456789abcdef0123456789abcdef",
            TaskStatus::Queued,
            Some("agent_run:c:/repo"),
        );
        row.kind = TASK_KIND_AGENT_RUN.into();
        store.insert(row);
        let runner = runner(store.clone(), CancellationToken::new());
        let outcome = runner
            .cancel("0123456789abcdef0123456789abcdef")
            .await
            .expect("cancel");
        assert_eq!(outcome, CancelOutcome::Cancelled);
        let row = store
            .rows
            .lock()
            .unwrap()
            .get("task:0123456789abcdef0123456789abcdef")
            .cloned()
            .expect("row");
        // WQ-8 R6: native terminal status, canonical marker kept in `error`.
        assert_eq!(row.status, "cancelled");
        assert_eq!(row.error.as_deref(), Some("cancelled"));
        assert_eq!(row.active_key, None);
        // Idempotent: a terminal task is not an error.
        let outcome = runner
            .cancel("0123456789abcdef0123456789abcdef")
            .await
            .expect("second cancel");
        assert_eq!(
            outcome,
            CancelOutcome::AlreadyFinished {
                status: "cancelled".into()
            }
        );
        assert!(store.calls().iter().any(|call| call == "cancel_queued"));
    }

    /// The agent checkpoint travels through the runner's checkpoint state and
    /// is persisted by the writer (the same channel as the memory counters).
    #[tokio::test]
    async fn agent_checkpoint_flows_through_the_runner() {
        struct AgentPass;
        impl TaskPass for AgentPass {
            fn run<'a>(
                &'a self,
                _params: &'a TaskParams,
                checkpoint: Option<&'a dyn PassCheckpoint>,
            ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
                Box::pin(async move {
                    let checkpoint = checkpoint.expect("runner checkpoint");
                    assert!(checkpoint.agent_checkpoint().is_none());
                    checkpoint.agent_progress(AgentCheckpoint {
                        backend: "opencode".into(),
                        session_id: "ses-1".into(),
                        turn: 2,
                        usage: Some(ibis_optimization::tasks::AgentUsageRecord {
                            input_tokens: 3,
                            output_tokens: 4,
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                    Ok(())
                })
            }
        }

        let store = Arc::new(FakeTaskStore::default());
        let runner = runner(store.clone(), CancellationToken::new());
        let outcome = runner
            .run_task(
                NewTask::memory_consolidate("proj", 20, 10, "test").unwrap(),
                &AgentPass,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, TaskRunOutcome::Completed { .. }));
        let row = store
            .rows
            .lock()
            .unwrap()
            .values()
            .next()
            .cloned()
            .expect("row");
        let agent = row
            .checkpoint
            .and_then(|checkpoint| checkpoint.agent)
            .expect("agent checkpoint");
        assert_eq!(agent.backend, "opencode");
        assert_eq!(agent.session_id, "ses-1");
        assert_eq!(agent.turn, 2);
        assert_eq!(agent.usage.expect("usage").total_tokens(), 7);
    }

    #[test]
    fn plain_task_id_accepts_every_documented_form() {
        let hex = "0123456789abcdef0123456789abcdef";
        for form in [
            hex.to_string(),
            format!("task:{hex}"),
            format!("task:\u{27e8}{hex}\u{27e9}"),
        ] {
            assert_eq!(plain_task_id(&form).unwrap(), format!("task:{hex}"));
        }
        assert!(plain_task_id("not-a-task").is_err());
    }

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

    fn agent_params(
        vendor: ibis_agents::AgentVendor,
        permission: &str,
    ) -> ibis_optimization::tasks::AgentRunParams {
        ibis_optimization::tasks::AgentRunParams {
            backend: vendor.key().to_string(),
            model: "test-model".to_string(),
            prompt: "do the thing".to_string(),
            cwd: std::env::temp_dir().display().to_string(),
            repository: String::new(),
            permission: permission.to_string(),
            sandbox: false,
            max_turns: 8,
            timeout_secs: 30,
            budget_tokens: None,
            fork_from: None,
        }
    }

    fn agent_pass(
        task_id: &str,
        runner: &TaskRunner,
        cfg: &ibis_core::config::Config,
        backend: Arc<ibis_agents::testing::RecordingBackend>,
    ) -> crate::agent_run::AgentRunPass {
        let backend = backend as Arc<dyn ibis_agents::AgentBackend>;
        crate::agent_run::AgentRunPass::new(
            task_id,
            Arc::new(cfg.clone()),
            Arc::new(ibis_agents::AgentRegistry::with_backends(vec![backend])),
            runner.approvals(),
            runner.control(),
        )
    }

    /// End-to-end through the E16 runner: claim -> pass -> completed row with
    /// the vendor usage in the checkpoint.
    #[tokio::test]
    async fn agent_run_runner_records_usage_and_checkpoint() {
        use ibis_agents::testing::RecordingBackend;
        use ibis_agents::{SessionOutcome, UsageInfo};

        let vendor = ibis_agents::AgentVendor::Opencode;
        let cfg = agent_config(vendor);
        let backend = Arc::new(RecordingBackend::new(vendor));
        backend.set_run_result(ibis_agents::testing::FakeRunResult::Ok(SessionOutcome {
            session_id: "vendor-session".to_string(),
            text: "answer".to_string(),
            turns: 2,
            usage: Some(UsageInfo {
                requests: 1,
                input_tokens: 9,
                output_tokens: 4,
                quota: "free".to_string(),
                detail: "vendor".to_string(),
                login_mode: String::new(),
            }),
            tool_events: Vec::new(),
        }));
        let store = Arc::new(FakeTaskStore::default());
        let runner = Arc::new(TaskRunner::with_runtime(
            store.clone(),
            TaskPolicy::new(30, 10, 3, 30),
            CancellationToken::new(),
            crate::approvals::ApprovalsQueue::new(Duration::from_secs(5)),
            crate::agent_run::AgentRunControl::new(),
        ));
        let new = NewTask::agent_run(agent_params(vendor, "read_only"), "test").unwrap();
        let start = match runner.begin(new).await.unwrap() {
            TaskBegin::Claimed(start) => start,
            other => panic!("expected a claimed task, got {other:?}"),
        };
        let task_id = record_id_to_plain(&start.row.id);
        assert!(
            runner.control().token(&task_id).is_some(),
            "the cancel token must exist as soon as the task is claimed"
        );
        let pass = agent_pass(&task_id, &runner, &cfg, backend);
        let outcome = runner.execute_agent(*start, &pass).await.unwrap();
        assert_eq!(
            outcome,
            TaskRunOutcome::Completed {
                task_id: task_id.clone()
            }
        );
        let row = store
            .rows
            .lock()
            .unwrap()
            .get(&task_id)
            .cloned()
            .expect("row");
        assert_eq!(row.status, "completed");
        let agent = row
            .checkpoint
            .and_then(|checkpoint| checkpoint.agent)
            .expect("agent checkpoint");
        assert_eq!(agent.session_id, "vendor-session");
        assert_eq!(agent.turn, 2);
        assert_eq!(agent.usage.expect("usage").total_tokens(), 13);
    }

    /// `ask` through the runner: the task stays running while the request is
    /// parked, and the operator's Allow lets it complete.
    #[tokio::test]
    async fn agent_run_runner_parks_on_ask_until_allowed() {
        use ibis_agents::testing::{FakeRunResult, RecordingBackend};
        use ibis_agents::SessionOutcome;

        let vendor = ibis_agents::AgentVendor::Opencode;
        let cfg = agent_config(vendor);
        let backend = Arc::new(RecordingBackend::new(vendor));
        backend.set_run_result(FakeRunResult::Ok(SessionOutcome {
            session_id: "s".to_string(),
            text: "ok".to_string(),
            turns: 1,
            usage: None,
            tool_events: Vec::new(),
        }));
        let store = Arc::new(FakeTaskStore::default());
        let runner = Arc::new(TaskRunner::with_runtime(
            store.clone(),
            TaskPolicy::new(30, 10, 3, 30),
            CancellationToken::new(),
            crate::approvals::ApprovalsQueue::new(Duration::from_secs(5)),
            crate::agent_run::AgentRunControl::new(),
        ));
        let new = NewTask::agent_run(agent_params(vendor, "ask"), "test").unwrap();
        let start = match runner.begin(new).await.unwrap() {
            TaskBegin::Claimed(start) => start,
            other => panic!("expected a claimed task, got {other:?}"),
        };
        let task_id = record_id_to_plain(&start.row.id);
        let pass = agent_pass(&task_id, &runner, &cfg, backend.clone());
        let run = {
            let runner = runner.clone();
            tokio::spawn(async move { runner.execute_agent(*start, &pass).await })
        };
        let pending = loop {
            let pending = runner.approvals().list();
            if !pending.is_empty() {
                break pending;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(pending[0].task_id, task_id);
        assert_eq!(pending[0].tool, "agent_turn");
        assert!(runner
            .approvals()
            .respond(&pending[0].task_id, &pending[0].request_id, true));
        let outcome = run.await.unwrap().unwrap();
        assert!(matches!(outcome, TaskRunOutcome::Completed { .. }));
        assert_eq!(backend.sessions_started.load(Ordering::SeqCst), 1);
    }

    /// `tasks/cancel` while the run is parked on `ask`: the approval is
    /// denied, the session never starts and the task is cancelled.
    #[tokio::test]
    async fn agent_run_runner_cancel_while_parked_on_ask() {
        use ibis_agents::testing::RecordingBackend;

        let vendor = ibis_agents::AgentVendor::Opencode;
        let cfg = agent_config(vendor);
        let backend = Arc::new(RecordingBackend::new(vendor));
        let store = Arc::new(FakeTaskStore::default());
        let runner = Arc::new(TaskRunner::with_runtime(
            store.clone(),
            TaskPolicy::new(30, 10, 3, 30),
            CancellationToken::new(),
            crate::approvals::ApprovalsQueue::new(Duration::from_secs(30)),
            crate::agent_run::AgentRunControl::new(),
        ));
        let new = NewTask::agent_run(agent_params(vendor, "ask"), "test").unwrap();
        let start = match runner.begin(new).await.unwrap() {
            TaskBegin::Claimed(start) => start,
            other => panic!("expected a claimed task, got {other:?}"),
        };
        let task_id = record_id_to_plain(&start.row.id);
        let pass = agent_pass(&task_id, &runner, &cfg, backend.clone());
        let run = {
            let runner = runner.clone();
            tokio::spawn(async move { runner.execute_agent(*start, &pass).await })
        };
        for _ in 0..200 {
            if !runner.approvals().list().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(runner.approvals().pending_for_task(&task_id), 1);
        let cancel = runner.cancel(&task_id).await.unwrap();
        assert_eq!(cancel, CancelOutcome::Signalled);
        let outcome = run.await.unwrap().unwrap();
        assert_eq!(
            outcome,
            TaskRunOutcome::Cancelled {
                task_id: task_id.clone()
            }
        );
        assert!(runner.approvals().list().is_empty());
        assert_eq!(backend.sessions_started.load(Ordering::SeqCst), 0);
        let row = store
            .rows
            .lock()
            .unwrap()
            .get(&task_id)
            .cloned()
            .expect("row");
        assert!(row
            .error
            .as_deref()
            .unwrap_or_default()
            .starts_with("cancelled"));
    }

    /// `tasks/cancel` through the runner: the session is aborted and the row
    /// is terminal with the cancellation marker.
    #[tokio::test]
    async fn agent_run_runner_cancel_marks_the_task_cancelled() {
        use ibis_agents::testing::{FakeRunResult, RecordingBackend};
        use ibis_agents::SessionOutcome;

        let vendor = ibis_agents::AgentVendor::Opencode;
        let cfg = agent_config(vendor);
        let mut recording = RecordingBackend::new(vendor);
        recording.delay = Duration::from_secs(5);
        recording.set_run_result(FakeRunResult::Ok(SessionOutcome {
            session_id: "s".to_string(),
            text: "late".to_string(),
            turns: 1,
            usage: None,
            tool_events: Vec::new(),
        }));
        let backend = Arc::new(recording);
        let store = Arc::new(FakeTaskStore::default());
        let runner = Arc::new(TaskRunner::with_runtime(
            store.clone(),
            TaskPolicy::new(30, 10, 3, 30),
            CancellationToken::new(),
            crate::approvals::ApprovalsQueue::new(Duration::from_secs(5)),
            crate::agent_run::AgentRunControl::new(),
        ));
        let new = NewTask::agent_run(agent_params(vendor, "read_only"), "test").unwrap();
        let start = match runner.begin(new).await.unwrap() {
            TaskBegin::Claimed(start) => start,
            other => panic!("expected a claimed task, got {other:?}"),
        };
        let task_id = record_id_to_plain(&start.row.id);
        let pass = agent_pass(&task_id, &runner, &cfg, backend.clone());
        let run = {
            let runner = runner.clone();
            tokio::spawn(async move { runner.execute_agent(*start, &pass).await })
        };
        for _ in 0..200 {
            if runner.control().token(&task_id).is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        let cancel = runner.cancel(&task_id).await.unwrap();
        assert_eq!(cancel, CancelOutcome::Signalled);
        let outcome = run.await.unwrap().unwrap();
        assert_eq!(
            outcome,
            TaskRunOutcome::Cancelled {
                task_id: task_id.clone()
            }
        );
        let row = store
            .rows
            .lock()
            .unwrap()
            .get(&task_id)
            .cloned()
            .expect("row");
        assert_eq!(row.status, "cancelled");
        assert!(row
            .error
            .as_deref()
            .unwrap_or_default()
            .starts_with("cancelled"));
        assert_eq!(backend.aborts.load(Ordering::SeqCst), 1);
    }

    /// A pass that publishes one checkpoint (so the writer observes the flag)
    /// and then waits for `should_continue` to flip.
    struct WaitingPass {
        observed: Arc<AtomicBool>,
    }

    impl TaskPass for WaitingPass {
        fn run<'a>(
            &'a self,
            _params: &'a TaskParams,
            checkpoint: Option<&'a dyn PassCheckpoint>,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
            Box::pin(async move {
                let checkpoint = checkpoint.expect("runner checkpoint");
                checkpoint.item_done("item-1", "ok", 1);
                for _ in 0..400 {
                    if !checkpoint.should_continue() {
                        self.observed.store(true, Ordering::SeqCst);
                        return Err(format!("{TASK_CANCELLED_PREFIX} foreign cancel"));
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err("the foreign cancel request was never observed".to_string())
            })
        }
    }

    /// WQ-8 A5: process B (no local token) cancels a task leased by process A.
    /// B only raises the durable flag and reports `Requested`; A's checkpoint
    /// observes it, aborts the pass and finishes the row as `cancelled`.
    #[tokio::test]
    async fn foreign_cancel_sets_the_flag_and_the_owner_aborts() {
        let store = Arc::new(FakeTaskStore::default());
        let owner = Arc::new(TaskRunner::with_runtime(
            store.clone(),
            TaskPolicy::new(30, 1, 3, 30),
            CancellationToken::new(),
            crate::approvals::ApprovalsQueue::new(Duration::from_secs(5)),
            crate::agent_run::AgentRunControl::new(),
        ));
        let foreign = TaskRunner::with_runtime(
            store.clone(),
            TaskPolicy::new(30, 1, 3, 30),
            CancellationToken::new(),
            crate::approvals::ApprovalsQueue::new(Duration::from_secs(5)),
            crate::agent_run::AgentRunControl::new(),
        );
        let start = match owner
            .begin(NewTask::memory_consolidate("proj", 20, 10, "test").unwrap())
            .await
            .unwrap()
        {
            TaskBegin::Claimed(start) => start,
            other => panic!("expected a claimed task, got {other:?}"),
        };
        let task_id = record_id_to_plain(&start.row.id);

        // A foreign process owns no token: it can only request the cancel.
        let outcome = foreign.cancel(&task_id).await.expect("foreign cancel");
        assert_eq!(
            outcome,
            CancelOutcome::Requested {
                task_id: task_id.clone()
            }
        );
        let requested = store.rows.lock().unwrap().get(&task_id).cloned().unwrap();
        assert!(requested.cancel_requested, "the durable flag is set");
        assert_eq!(requested.status, "running", "B never writes the status");

        let observed = Arc::new(AtomicBool::new(false));
        let pass = WaitingPass {
            observed: observed.clone(),
        };
        let outcome = owner.execute_start(*start, &pass).await.unwrap();
        assert_eq!(
            outcome,
            TaskRunOutcome::Cancelled {
                task_id: task_id.clone()
            }
        );
        assert!(
            observed.load(Ordering::SeqCst),
            "the owner aborted the pass"
        );
        let row = store.rows.lock().unwrap().get(&task_id).cloned().unwrap();
        assert_eq!(row.status, "cancelled");
        assert_eq!(row.active_key, None);
        assert!(row
            .error
            .as_deref()
            .unwrap_or_default()
            .starts_with("cancelled"));

        // Terminal rows and unknown ids answer clearly instead of hanging.
        let terminal = foreign.cancel(&task_id).await.expect("terminal cancel");
        assert_eq!(
            terminal,
            CancelOutcome::AlreadyFinished {
                status: "cancelled".into()
            }
        );
        let unknown = foreign
            .cancel("0123456789abcdef0123456789abcdef")
            .await
            .expect_err("unknown task");
        assert!(unknown.contains("not found"), "{unknown}");
    }

    /// A5 fencing: a stale owner that lost the lease to a takeover cannot
    /// finish; the outcome says who owns the row now.
    #[tokio::test]
    async fn stale_owner_finish_is_fenced_with_an_actionable_reason() {
        let store = Arc::new(FakeTaskStore::default());
        let runner = Arc::new(TaskRunner::with_runtime(
            store.clone(),
            TaskPolicy::new(30, 10, 3, 30),
            CancellationToken::new(),
            crate::approvals::ApprovalsQueue::new(Duration::from_secs(5)),
            crate::agent_run::AgentRunControl::new(),
        ));
        let start = match runner
            .begin(NewTask::memory_consolidate("proj", 20, 10, "test").unwrap())
            .await
            .unwrap()
        {
            TaskBegin::Claimed(start) => start,
            other => panic!("expected a claimed task, got {other:?}"),
        };
        let task_id = record_id_to_plain(&start.row.id);
        // Simulate the takeover: another process owns the next epoch.
        {
            let mut rows = store.rows.lock().unwrap();
            let row = rows.get_mut(&task_id).expect("row");
            row.lease_owner = Some("successor".into());
            row.lease_epoch = 2;
        }
        let outcome = runner.execute_start(*start, &FakePass::ok()).await.unwrap();
        let TaskRunOutcome::LeaseLost { reason, .. } = outcome else {
            panic!("a stale owner must not finish: {outcome:?}");
        };
        assert!(reason.contains("fenced"), "{reason}");
        assert!(reason.contains("successor"), "{reason}");
        assert!(reason.contains("epoch 2"), "{reason}");
        // The successor's row was not touched by the stale owner.
        let row = store.rows.lock().unwrap().get(&task_id).cloned().unwrap();
        assert_eq!(row.status, "running");
        assert_eq!(row.lease_owner.as_deref(), Some("successor"));
    }

    /// WQ-8 A4: the boot drain dispatches a queued `agent_run` through the
    /// real `AgentRunPass`, skips a cancelled queued task, and a second drain
    /// is a no-op (the claim + `active_key` are the duplicate guard).
    #[tokio::test]
    async fn boot_drain_runs_queued_agent_runs_once() {
        use ibis_agents::testing::{FakeRunResult, RecordingBackend};
        use ibis_agents::SessionOutcome;

        let vendor = ibis_agents::AgentVendor::Opencode;
        let cfg = Arc::new(agent_config(vendor));
        let backend = Arc::new(RecordingBackend::new(vendor));
        backend.set_run_result(FakeRunResult::Ok(SessionOutcome {
            session_id: "drained".to_string(),
            text: "ok".to_string(),
            turns: 1,
            usage: None,
            tool_events: Vec::new(),
        }));
        let registry = Arc::new(ibis_agents::AgentRegistry::with_backends(vec![
            backend.clone() as Arc<dyn ibis_agents::AgentBackend>,
        ]));

        let store = Arc::new(FakeTaskStore::default());
        let queued_id = new_task_id();
        let params = TaskParams {
            max_items: 0,
            max_llm_summaries: 0,
            mode: TASK_KIND_AGENT_RUN.into(),
            agent: Some(agent_params(vendor, "read_only")),
            momentum_acc: None,
            cluster_id: None,
            invariant_id: None,
            similarity_min: None,
            decision_subject: None,
            decision_reason: None,
            decision_policy: None,
            decision_evidence: None,
        };
        let mut queued = task_row(&queued_id, TaskStatus::Queued, Some("agent_run:repo-a"));
        queued.kind = TASK_KIND_AGENT_RUN.into();
        queued.params = Some(params.clone());
        store.insert(queued);

        let cancelled_id = new_task_id();
        let mut cancelled = task_row(&cancelled_id, TaskStatus::Queued, Some("agent_run:repo-b"));
        cancelled.kind = TASK_KIND_AGENT_RUN.into();
        cancelled.params = Some(params);
        store.insert(cancelled);

        let runner = Arc::new(TaskRunner::with_runtime(
            store.clone(),
            TaskPolicy::new(30, 10, 3, 30),
            CancellationToken::new(),
            crate::approvals::ApprovalsQueue::new(Duration::from_secs(5)),
            crate::agent_run::AgentRunControl::new(),
        ));
        // A cancelled queued task is skipped by the drain.
        assert_eq!(
            runner
                .cancel(&format!("task:{cancelled_id}"))
                .await
                .unwrap(),
            CancelOutcome::Cancelled
        );

        assert_eq!(
            runner
                .drain_queued_agent_runs_with(cfg.clone(), registry.clone())
                .await,
            1,
            "exactly one queued agent_run is dispatched"
        );
        let mut status = String::new();
        for _ in 0..400 {
            status = store
                .rows
                .lock()
                .unwrap()
                .get(&format!("task:{queued_id}"))
                .map(|row| row.status.clone())
                .unwrap_or_default();
            if status == "completed" || status == "failed" || status == "cancelled" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(status, "completed", "the drained run completes");
        let cancelled = store
            .rows
            .lock()
            .unwrap()
            .get(&format!("task:{cancelled_id}"))
            .cloned()
            .expect("row");
        assert_eq!(cancelled.status, "cancelled");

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
    }
}
