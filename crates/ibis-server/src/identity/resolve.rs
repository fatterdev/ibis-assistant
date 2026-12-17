//! WQ-13 B5/B6.2: the recorded continuation resolution (`ibis identity
//! resolve`) and the repo operations it applies. No MCP tool is added.
//!
//! The task is the recorded abstention; a resolution claims it with the E16
//! lease, applies the outcome idempotently, records the resolution in
//! `decision_evidence.resolution` and finishes it. The CLI is strict about
//! embeddings by default: the vector is computed before the claim, so a
//! provider/embed failure leaves the task queued and writes nothing;
//! `--no-embedding` writes the lexical memory.

use std::sync::Arc;

use serde::Serialize;
use serde_json::{json, Value as JsonValue};

use ibis_ai::AIProvider;
use ibis_core::config::Config;
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::ids::{is_safe_record_id, record_id_to_plain};
use ibis_db::value::Value;
use ibis_optimization::tasks::{TaskPolicy, TaskStatus};
use ibis_search::memory::learning::{
    append_learning_event, append_learning_reversal, identity_learning_event,
};
use ibis_search::rows;

use crate::repo_identity::{
    lookup_repo, record_fork_edge, update_current_remote, update_label, upsert_remote_history,
};
use crate::tasks::{DbTaskStore, TaskRow, TaskStore};

use super::continuation::deterministic_repo_id;
use super::project::observed_at;
use super::recorder::{
    continued_memory_spec, embed_identity_text, forked_memory_spec, write_identity_memory,
    write_prepared_identity_memory, PreparedIdentityMemory,
};
/// The durable event a continuation resolution records.
pub const IDENTITY_CONTINUED_EVENT: &str = "identity_continued";
/// The durable event a fork records.
pub const IDENTITY_FORKED_EVENT: &str = "identity_forked";
/// WQ-13 C5: the append-only reversal fact an undo records.
pub const IDENTITY_CONTINUED_UNDONE_EVENT: &str = "identity_continued_undone";

/// The outcome a recorded identity resolution applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ContinuationOutcome {
    Continued,
    Forked,
    Ambiguous,
}

impl ContinuationOutcome {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "continued" => Some(Self::Continued),
            "forked" => Some(Self::Forked),
            "ambiguous" => Some(Self::Ambiguous),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Continued => "continued",
            Self::Forked => "forked",
            Self::Ambiguous => "ambiguous",
        }
    }
}

/// One applied resolution, ready to be reported and persisted.
#[derive(Debug, Clone, Serialize)]
pub struct ResolutionReport {
    pub task: String,
    pub outcome: String,
    pub replayed: bool,
    pub repo: Option<String>,
    pub parent: Option<String>,
    pub remote: Option<String>,
    pub event: Option<String>,
    pub memory: Option<String>,
    pub task_status: String,
    pub reason: String,
}

struct AppliedResolution {
    repo: String,
    parent: Option<String>,
    remote: String,
    event: &'static str,
    memory: Option<String>,
}

/// Resolves one queued identity task and applies the recorded outcome.
///
/// The task is claimed with the E16 lease (queued → running), the outcome is
/// applied idempotently, the resolution is written into
/// `decision_evidence.resolution`, and the task is finished (running →
/// completed, `active_key = NONE`). A completed task with the same outcome is
/// a replay: nothing is applied again. `ambiguous` records a further
/// abstention and leaves the task queued.
///
/// `extra` is the C5 auto-decision context (the provider record, the previous
/// remote and the undo command) merged into the resolution object. The CLI
/// passes `None`, so its resolution record stays byte-identical to B6.2.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_identity_task(
    db: &dyn Executor,
    store: &dyn TaskStore,
    task_id: &str,
    outcome: ContinuationOutcome,
    reason: &str,
    actor: &str,
    embedder: Option<Arc<dyn AIProvider>>,
    extra: Option<&JsonValue>,
) -> Result<ResolutionReport, String> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("--reason must not be empty".to_string());
    }
    let actor = if actor.trim().is_empty() {
        "identity_resolve"
    } else {
        actor.trim()
    };
    let row = store
        .get(task_id)
        .await?
        .ok_or_else(|| format!("task `{task_id}` not found"))?;
    validate_identity_task(&row)?;
    let mut params = row
        .params
        .clone()
        .ok_or_else(|| format!("task `{task_id}` has no params"))?;
    let mut evidence: JsonValue = serde_json::from_str(
        params
            .decision_evidence
            .as_deref()
            .ok_or_else(|| format!("task `{task_id}` has no decision_evidence"))?,
    )
    .map_err(|error| format!("task `{task_id}` decision_evidence is not JSON: {error}"))?;

    if row.status == TaskStatus::Completed.as_str() {
        let resolution = evidence
            .get("resolution")
            .ok_or_else(|| format!("completed identity task `{task_id}` has no resolution"))?;
        let stored = resolution
            .get("outcome")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        if stored != outcome.as_str() {
            return Err(format!(
                "task `{task_id}` is already resolved as `{stored}`; refusing to apply `{}`",
                outcome.as_str()
            ));
        }
        return Ok(report_from_resolution(
            &row, resolution, outcome, reason, true,
        ));
    }
    if row.status != TaskStatus::Queued.as_str() {
        return Err(format!(
            "task `{task_id}` is `{}`; only a queued identity task can be resolved",
            row.status
        ));
    }

    if outcome == ContinuationOutcome::Ambiguous {
        let previous = params.decision_reason.clone().unwrap_or_default();
        params.decision_reason = Some(format!("{previous} (resolution abstained: {reason})"));
        let mut resolution = json!({
            "outcome": outcome.as_str(),
            "reason": reason,
            "actor": actor,
            "at": observed_at(),
            "task_status": "queued",
        });
        merge_resolution_extra(&mut resolution, extra);
        evidence["resolution"] = resolution;
        params.decision_evidence = Some(evidence.to_string());
        update_task_params_queued(db, task_id, &params).await?;
        return Ok(ResolutionReport {
            task: record_id_to_plain(&row.id),
            outcome: outcome.as_str().to_string(),
            replayed: false,
            repo: None,
            parent: evidence
                .get("candidate")
                .and_then(JsonValue::as_str)
                .map(str::to_string),
            remote: evidence
                .get("remote")
                .and_then(JsonValue::as_str)
                .map(str::to_string),
            event: None,
            memory: None,
            task_status: TaskStatus::Queued.as_str().to_string(),
            reason: reason.to_string(),
        });
    }

    // WQ-13 B6.2: build the memory and compute its embedding **before** the
    // claim. A provider/embed failure therefore leaves the task queued and
    // writes nothing (the strict CLI contract); the best-effort boot path is
    // separate.
    let prepared =
        prepare_identity_memory(&evidence, outcome, reason, task_id, embedder.as_deref()).await?;

    let owner = format!("identity_resolve:{}", uuid::Uuid::new_v4().simple());
    let policy = TaskPolicy::default();
    let claimed = store
        .claim(task_id, &owner, &policy)
        .await?
        .ok_or_else(|| {
            format!("task `{task_id}` is already running or terminal; retry after it settles")
        })?;
    let epoch = claimed.lease_epoch;
    let applied = apply_resolution(db, task_id, &evidence, outcome, actor, prepared).await;
    let applied = match applied {
        Ok(applied) => applied,
        Err(error) => {
            let _ = store.requeue(task_id, &owner, epoch).await;
            return Err(error);
        }
    };
    tracing::info!(
        target: "repo_identity",
        event = applied.event,
        repo = %applied.repo,
        parent = applied.parent.as_deref().unwrap_or(""),
        remote = %applied.remote,
        task = %record_id_to_plain(&row.id),
        "identity_resolution"
    );
    evidence["resolution"] = json!({
        "outcome": outcome.as_str(),
        "reason": reason,
        "actor": actor,
        "at": observed_at(),
        "repo": applied.repo,
        "parent": applied.parent,
        "remote": applied.remote,
        "event": applied.event,
        "memory": applied.memory,
        "task_status": "completed",
    });
    if let Some(extra) = extra {
        if let Some(resolution) = evidence.get_mut("resolution") {
            merge_resolution_extra(resolution, Some(extra));
        }
    }
    params.decision_reason = Some(reason.to_string());
    params.decision_evidence = Some(evidence.to_string());
    if !update_task_params_fenced(db, task_id, &owner, epoch, &params).await? {
        let _ = store.requeue(task_id, &owner, epoch).await;
        return Err(format!(
            "task `{task_id}` lease was lost before the resolution could be recorded; \
             retry is safe (the fork id and the memory id are deterministic)"
        ));
    }
    // WQ-13 C3: a `continued`/`forked` resolution overturns the deterministic
    // `ambiguous` judgement on the tense brief. The event is appended, never
    // written over the brief evidence; a learning failure is logged and never
    // changes the resolution or the task status.
    if let Some(event) = identity_learning_event(
        &record_id_to_plain(&row.id),
        params.decision_subject.as_deref().unwrap_or(""),
        outcome.as_str(),
        &evidence,
        extra,
        actor,
        reason,
        observed_at(),
    ) {
        if let Err(error) = append_learning_event(db, &event).await {
            tracing::warn!(
                target: "repo_identity",
                task = %record_id_to_plain(&row.id),
                "learning_event_failed: {error}"
            );
        }
    }
    let checkpoint = row.checkpoint.clone().unwrap_or_default();
    if !store
        .finish(
            task_id,
            &owner,
            epoch,
            TaskStatus::Completed,
            None,
            &checkpoint,
        )
        .await?
    {
        return Err(format!(
            "task `{task_id}` finish was fenced; the resolution is recorded and a retry is safe"
        ));
    }
    Ok(ResolutionReport {
        task: record_id_to_plain(&row.id),
        outcome: outcome.as_str().to_string(),
        replayed: false,
        repo: Some(applied.repo),
        parent: applied.parent,
        remote: Some(applied.remote),
        event: Some(applied.event.to_string()),
        memory: applied.memory,
        task_status: TaskStatus::Completed.as_str().to_string(),
        reason: reason.to_string(),
    })
}

fn validate_identity_task(row: &TaskRow) -> Result<(), String> {
    let task_id = record_id_to_plain(&row.id);
    if row.kind != ibis_optimization::tasks::TASK_KIND_MEMORY_REFLECT {
        return Err(format!(
            "task `{task_id}` is `{}`, not a memory_reflect task",
            row.kind
        ));
    }
    let Some(params) = row.params.as_ref() else {
        return Err(format!("task `{task_id}` has no params"));
    };
    if params.cluster_id.is_some() {
        return Err(format!(
            "task `{task_id}` is a cluster reflection, not an identity decision"
        ));
    }
    if params
        .decision_subject
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return Err(format!(
            "task `{task_id}` is not an identity decision (no decision_subject)"
        ));
    }
    if params
        .decision_evidence
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return Err(format!(
            "task `{task_id}` is not an identity decision (no decision_evidence)"
        ));
    }
    Ok(())
}

async fn apply_resolution(
    db: &dyn Executor,
    task_id: &str,
    evidence: &JsonValue,
    outcome: ContinuationOutcome,
    actor: &str,
    prepared: Option<PreparedIdentityMemory>,
) -> Result<AppliedResolution, String> {
    let candidate = evidence
        .get("candidate")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "the identity task has no candidate".to_string())?;
    let remote = evidence
        .get("remote")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "the identity task has no remote".to_string())?;
    let label = evidence
        .get("label")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let key = task_key(task_id)?;
    match outcome {
        ContinuationOutcome::Continued => {
            apply_continuation(db, candidate, label, remote).await?;
            let prepared = prepared.ok_or_else(|| {
                "the continued resolution has no prepared identity memory".to_string()
            })?;
            let memory = write_prepared_identity_memory(
                db,
                &prepared.spec,
                &key,
                actor,
                &prepared.embedding,
            )
            .await?;
            Ok(AppliedResolution {
                repo: candidate.to_string(),
                parent: None,
                remote: remote.to_string(),
                event: IDENTITY_CONTINUED_EVENT,
                memory: Some(memory),
            })
        }
        ContinuationOutcome::Forked => {
            let prepared = prepared.ok_or_else(|| {
                "the forked resolution has no prepared identity memory".to_string()
            })?;
            let new_repo = prepared.spec.repo.clone();
            create_fork_repo(db, &new_repo, label, remote).await?;
            record_fork_edge(db, &new_repo, candidate).await?;
            let memory = write_prepared_identity_memory(
                db,
                &prepared.spec,
                &key,
                actor,
                &prepared.embedding,
            )
            .await?;
            Ok(AppliedResolution {
                repo: new_repo,
                parent: Some(candidate.to_string()),
                remote: remote.to_string(),
                event: IDENTITY_FORKED_EVENT,
                memory: Some(memory),
            })
        }
        ContinuationOutcome::Ambiguous => {
            Err("an ambiguous resolution is recorded without applying a repo change".to_string())
        }
    }
}

/// Builds the identity memory for a non-ambiguous outcome and embeds its exact
/// text when a provider is supplied. `None` (no embedder) keeps the memory
/// lexical (`--no-embedding`).
async fn prepare_identity_memory(
    evidence: &JsonValue,
    outcome: ContinuationOutcome,
    reason: &str,
    task_id: &str,
    embedder: Option<&dyn AIProvider>,
) -> Result<Option<PreparedIdentityMemory>, String> {
    let candidate = evidence
        .get("candidate")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "the identity task has no candidate".to_string())?;
    let remote = evidence
        .get("remote")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "the identity task has no remote".to_string())?;
    let key = task_key(task_id)?;
    let spec = match outcome {
        ContinuationOutcome::Continued => continued_memory_spec(candidate, remote, reason, task_id),
        ContinuationOutcome::Forked => {
            let new_repo = deterministic_repo_id(&key);
            forked_memory_spec(candidate, &new_repo, remote, reason, task_id)
        }
        ContinuationOutcome::Ambiguous => return Ok(None),
    };
    let embedding = match embedder {
        Some(provider) => embed_identity_text(provider, &spec.title, &spec.content).await?,
        None => Vec::new(),
    };
    Ok(Some(PreparedIdentityMemory { spec, embedding }))
}

/// WQ-13 B5: applies a recorded `continued` resolution to the candidate repo.
///
/// The id is reused; the label and the current remote move; the append-only
/// `repo_remote` history grows (or reactivates an old row); the home scope is
/// ensured. No memory is re-parented and no new repo is minted.
pub async fn apply_continuation(
    db: &dyn Executor,
    repo_id: &str,
    label: &str,
    remote: &str,
) -> Result<(), String> {
    let Some(existing) = lookup_repo(db, repo_id).await? else {
        return Err(format!(
            "the continuation candidate {repo_id} does not exist in the store"
        ));
    };
    if existing.status != "active" {
        return Err(format!(
            "the continuation candidate {repo_id} is {}; reactivate it before continuing",
            existing.status
        ));
    }
    if !label.trim().is_empty() {
        update_label(db, repo_id, label).await?;
    }
    if !remote.trim().is_empty() {
        if existing.remote != remote {
            update_current_remote(db, repo_id, remote).await?;
        }
        upsert_remote_history(db, repo_id, remote).await?;
    }
    if let Err(error) = ibis_search::memory::scope::ensure_home_scope(db, repo_id).await {
        tracing::warn!(
            target: "repo_identity",
            repo = %repo_id,
            "home_scope_continue_failed: {error}"
        );
    }
    Ok(())
}

/// WQ-13 B5: creates (or idempotently reopens) the repo a `forked` resolution
/// minted, with its own remote history and home scope. The caller records the
/// permanent `forked_from` edge.
pub async fn create_fork_repo(
    db: &dyn Executor,
    repo_id: &str,
    label: &str,
    remote: &str,
) -> Result<(), String> {
    match lookup_repo(db, repo_id).await? {
        Some(existing) => {
            if !label.trim().is_empty() {
                update_label(db, repo_id, label).await?;
            }
            if !remote.trim().is_empty() && existing.remote != remote {
                update_current_remote(db, repo_id, remote).await?;
            }
        }
        None => crate::repo_identity::create_repo(db, repo_id, label, remote).await?,
    }
    if !remote.trim().is_empty() {
        upsert_remote_history(db, repo_id, remote).await?;
    }
    if let Err(error) = ibis_search::memory::scope::ensure_home_scope(db, repo_id).await {
        tracing::warn!(
            target: "repo_identity",
            repo = %repo_id,
            "home_scope_fork_failed: {error}"
        );
    }
    Ok(())
}

fn task_key(task_id: &str) -> Result<String, String> {
    let record =
        ibis_optimization::tasks::task_record_id(task_id).map_err(|error| error.to_string())?;
    Ok(record
        .trim_start_matches("task:")
        .trim_matches(|c| c == '\u{27e8}' || c == '\u{27e9}')
        .to_string())
}

/// Merges the C5 auto-decision context into the resolution object. A no-op for
/// the CLI path (`extra = None`), so its record stays byte-identical.
fn merge_resolution_extra(resolution: &mut JsonValue, extra: Option<&JsonValue>) {
    if let (Some(JsonValue::Object(extra)), JsonValue::Object(target)) = (extra, resolution) {
        for (key, value) in extra {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn report_from_resolution(
    row: &TaskRow,
    resolution: &JsonValue,
    outcome: ContinuationOutcome,
    reason: &str,
    replayed: bool,
) -> ResolutionReport {
    ResolutionReport {
        task: record_id_to_plain(&row.id),
        outcome: outcome.as_str().to_string(),
        replayed,
        repo: resolution
            .get("repo")
            .and_then(JsonValue::as_str)
            .map(str::to_string),
        parent: resolution
            .get("parent")
            .and_then(JsonValue::as_str)
            .map(str::to_string),
        remote: resolution
            .get("remote")
            .and_then(JsonValue::as_str)
            .map(str::to_string),
        event: resolution
            .get("event")
            .and_then(JsonValue::as_str)
            .map(str::to_string),
        memory: resolution
            .get("memory")
            .and_then(JsonValue::as_str)
            .map(str::to_string),
        task_status: TaskStatus::Completed.as_str().to_string(),
        reason: resolution
            .get("reason")
            .and_then(JsonValue::as_str)
            .unwrap_or(reason)
            .to_string(),
    }
}

async fn update_task_params_queued(
    db: &dyn Executor,
    task_id: &str,
    params: &ibis_optimization::tasks::TaskParams,
) -> Result<(), String> {
    let record =
        ibis_optimization::tasks::task_record_id(task_id).map_err(|error| error.to_string())?;
    if !is_safe_record_id(&record) {
        return Err(format!("invalid task id {task_id:?}"));
    }
    let mut vars = Vars::new();
    vars.insert("params".into(), Value::from_t(params.clone()));
    let outcome = db
        .smart_query(
            &format!(
                "UPDATE {record} SET params = $params, updated_at = time::now() \
                 WHERE status = 'queued' RETURN AFTER;"
            ),
            vars,
        )
        .await
        .map_err(|error| format!("update identity task params: {error}"))?;
    if rows::normalize_rows(&outcome)
        .unwrap_or_default()
        .is_empty()
    {
        return Err(format!(
            "task `{task_id}` is no longer queued; the resolution was not recorded"
        ));
    }
    Ok(())
}

async fn update_task_params_fenced(
    db: &dyn Executor,
    task_id: &str,
    owner: &str,
    epoch: i64,
    params: &ibis_optimization::tasks::TaskParams,
) -> Result<bool, String> {
    let record =
        ibis_optimization::tasks::task_record_id(task_id).map_err(|error| error.to_string())?;
    if !is_safe_record_id(&record) {
        return Err(format!("invalid task id {task_id:?}"));
    }
    let mut vars = Vars::new();
    vars.insert("owner".into(), Value::from_t(owner));
    vars.insert("epoch".into(), Value::from_t(epoch));
    vars.insert("params".into(), Value::from_t(params.clone()));
    let outcome = db
        .smart_query(
            &format!(
                "UPDATE {record} SET params = $params, updated_at = time::now() \
                 WHERE lease_owner = $owner AND lease_epoch = $epoch AND status = 'running' \
                 RETURN AFTER;"
            ),
            vars,
        )
        .await
        .map_err(|error| format!("update identity task params: {error}"))?;
    Ok(!rows::normalize_rows(&outcome)
        .unwrap_or_default()
        .is_empty())
}

// ─────────────────────────────────────────────────────────────────────────
// WQ-13 C5 — the append-only undo of a recorded continuation (no MCP tool)
// ─────────────────────────────────────────────────────────────────────────

/// The result of `ibis identity undo`.
#[derive(Debug, Clone, Serialize)]
pub struct IdentityUndoReport {
    pub decision: String,
    pub replayed: bool,
    pub repo: String,
    pub restored_remote: String,
    pub overturned_remote: String,
    pub memory: String,
    pub resolution_memory: Option<String>,
    pub task_status: String,
    pub reason: String,
}

/// Undoes a recorded `continued` decision: restores the previous current
/// remote, appends a reversal fact (a new `decision` memory that supersedes the
/// continuation memory) and leaves the task row and its resolution untouched.
///
/// Only a `continued` resolution is reversible here: a `forked` edge is
/// permanent (D5) and an `ambiguous` task is not resolved. The undo requires
/// the `previous_remote` the auto decision recorded; a CLI resolution (B6.2)
/// has no such field and is refused instead of guessing.
pub async fn undo_identity_decision(
    db: &dyn Executor,
    store: &dyn TaskStore,
    decision_id: &str,
    reason: &str,
    actor: &str,
    embedder: Option<Arc<dyn AIProvider>>,
) -> Result<IdentityUndoReport, String> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("--reason must not be empty".to_string());
    }
    let actor = if actor.trim().is_empty() {
        "identity_undo"
    } else {
        actor.trim()
    };
    let row = store
        .get(decision_id)
        .await?
        .ok_or_else(|| format!("task `{decision_id}` not found"))?;
    validate_identity_task(&row)?;
    let params = row
        .params
        .clone()
        .ok_or_else(|| format!("task `{decision_id}` has no params"))?;
    let evidence: JsonValue = serde_json::from_str(
        params
            .decision_evidence
            .as_deref()
            .ok_or_else(|| format!("task `{decision_id}` has no decision_evidence"))?,
    )
    .map_err(|error| format!("task `{decision_id}` decision_evidence is not JSON: {error}"))?;
    let resolution = evidence
        .get("resolution")
        .ok_or_else(|| format!("task `{decision_id}` has no recorded resolution"))?;
    let outcome = resolution
        .get("outcome")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    match outcome {
        "continued" => {}
        "forked" => {
            return Err(format!(
                "task `{decision_id}` recorded `forked`; the fork edge is permanent (D5) and \
                 cannot be undone"
            ))
        }
        "ambiguous" => {
            return Err(format!(
                "task `{decision_id}` recorded `ambiguous`; it is not a resolution"
            ))
        }
        other => {
            return Err(format!(
                "task `{decision_id}` recorded an unknown outcome `{other}`"
            ))
        }
    }
    let repo = resolution
        .get("repo")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if !ibis_db::ids::is_repo_id(&repo) {
        return Err(format!(
            "task `{decision_id}` resolution has no assigned repo id"
        ));
    }
    let overturned_remote = resolution
        .get("remote")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let previous_remote = resolution
        .get("previous_remote")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if previous_remote.is_empty() {
        return Err(format!(
            "task `{decision_id}` resolution does not record the previous remote; restore the \
             current remote manually (remote_history is append-only)"
        ));
    }
    let resolution_memory = resolution
        .get("memory")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    let key = task_key(decision_id)?;
    let memory_id = ibis_db::ids::format_record_id(
        "memory",
        &format!("{IDENTITY_CONTINUED_UNDONE_EVENT}_{key}"),
    );
    if !is_safe_record_id(&memory_id) {
        return Err(format!("invalid reversal memory id {memory_id:?}"));
    }
    let existing = db
        .smart_query(&format!("SELECT id FROM {memory_id} LIMIT 1;"), Vars::new())
        .await
        .map_err(|error| format!("reversal memory lookup: {error}"))?;
    if !rows::normalize_rows(&existing)
        .unwrap_or_default()
        .is_empty()
    {
        // A replay still closes the learning reversal if a crash happened
        // between the reversal memory and the learning fact (idempotent).
        if let Err(error) =
            append_learning_reversal(db, decision_id, reason, actor, observed_at()).await
        {
            tracing::warn!(
                target: "repo_identity",
                decision = %decision_id,
                "learning_reversal_failed: {error}"
            );
        }
        return Ok(IdentityUndoReport {
            decision: record_id_to_plain(&row.id),
            replayed: true,
            repo,
            restored_remote: previous_remote,
            overturned_remote,
            memory: memory_id,
            resolution_memory,
            task_status: row.status.clone(),
            reason: reason.to_string(),
        });
    }
    if row.status != TaskStatus::Completed.as_str() {
        return Err(format!(
            "task `{decision_id}` is `{}`; only a completed continuation can be undone",
            row.status
        ));
    }

    // 1. Restore the previous current remote. The old remote is already in
    //    remote_history; the continuation's remote becomes inactive, no row is
    //    deleted.
    update_current_remote(db, &repo, &previous_remote).await?;
    upsert_remote_history(db, &repo, &previous_remote).await?;

    // 2. Append the reversal fact. The original task row and its resolution
    //    are never mutated; the reversal is the new record.
    let title = format!("identity_continued undone: `{overturned_remote}` -> `{repo}`");
    let content = format!(
        "Repository identity continuation undone: the repo `{repo}` is restored to the remote \
         `{previous_remote}` and the continuation to `{overturned_remote}` is overturned. Reason: \
         {reason}. Recorded by {actor} at {}. The old remote stays in remote_history \
         (append-only); the original decision `{decision_id}` and its resolution row are \
         unchanged.",
        chrono::Utc::now().to_rfc3339()
    );
    let details = json!({
        "identity_event": IDENTITY_CONTINUED_UNDONE_EVENT,
        "repo": repo,
        "decision": decision_id,
        "resolution_memory": resolution_memory,
        "restored_remote": previous_remote,
        "overturned_remote": overturned_remote,
        "reason": reason,
        "overturned": true,
        "undo_of": decision_id,
        "at": chrono::Utc::now().to_rfc3339(),
    });
    let memory = write_identity_memory(
        db,
        &repo,
        IDENTITY_CONTINUED_UNDONE_EVENT,
        &key,
        &title,
        &content,
        details,
        actor,
        embedder,
    )
    .await?;

    // 3. Mark the continuation memory overturned through the existing
    //    supersession edge + an append-only status change. Its content and
    //    edges are preserved.
    if let Some(resolution_memory) = resolution_memory.as_deref() {
        if is_safe_record_id(resolution_memory) {
            db.smart_query(
                &format!("RELATE {memory}->supersedes->{resolution_memory};"),
                Vars::new(),
            )
            .await
            .map_err(|error| format!("record the reversal supersession: {error}"))?;
            db.smart_query(
                &format!(
                    "UPDATE {resolution_memory} SET status = 'superseded', \
                     updated_at = time::now();"
                ),
                Vars::new(),
            )
            .await
            .map_err(|error| format!("mark the continuation memory superseded: {error}"))?;
        }
    }
    // WQ-13 C3: the undo appends the inverse learning fact; the original event
    // is never deleted or rewritten. A learning failure is logged and never
    // changes the undo.
    if let Err(error) =
        append_learning_reversal(db, decision_id, reason, actor, observed_at()).await
    {
        tracing::warn!(
            target: "repo_identity",
            decision = %decision_id,
            "learning_reversal_failed: {error}"
        );
    }
    tracing::info!(
        target: "repo_identity",
        event = "identity_decision_overturned",
        decision = %decision_id,
        repo = %repo,
        restored_remote = %previous_remote,
        memory = %memory,
        "identity_decision_overturned"
    );
    Ok(IdentityUndoReport {
        decision: record_id_to_plain(&row.id),
        replayed: false,
        repo,
        restored_remote: previous_remote,
        overturned_remote,
        memory,
        resolution_memory,
        task_status: row.status.clone(),
        reason: reason.to_string(),
    })
}

// ─────────────────────────────────────────────────────────────────────────
// WQ-13 B5 — in-process `ibis identity resolve` surface (no MCP tool)
// ─────────────────────────────────────────────────────────────────────────

const IDENTITY_HELP: &str = "\
ibis identity resolve --task <id> --outcome continued|forked|ambiguous --reason <text>
  [--no-embedding]
ibis identity undo --decision <id> --reason <text>

Resolves the recorded abstention of a rename-continuation judgement on the
configured store, or undoes a recorded `continued` decision. No MCP tool is
added: these are in-process administrative commands. Resolve embeds the
continuation memory with the configured provider by default and fails (leaving
the task queued) when that provider is unavailable; --no-embedding writes the
lexical memory instead. Undo restores the previous current remote (the old
remote stays in remote_history; history is append-only), appends a reversal
fact and never mutates the original resolution row; it needs no provider.
Store overrides (ops/tests):
  --url <ws>  --ns <ns>  --db <db>  --user <user>  --pass <pass>
";

/// CLI entry: prints errors on stderr and returns the process exit code
/// (0 = applied/replayed, 1 = store/validation failure, 2 = usage).
pub fn run_identity_cli(args: &[String]) -> i32 {
    match run_identity(args) {
        Ok(()) => 0,
        Err((code, message)) => {
            eprintln!("identity: {message}");
            code
        }
    }
}

struct IdentityResolveArgs {
    task: String,
    outcome: ContinuationOutcome,
    reason: String,
    no_embedding: bool,
    url: Option<String>,
    ns: Option<String>,
    db_name: Option<String>,
    user: Option<String>,
    pass: Option<String>,
}

/// Pure parser for `ibis identity resolve` (unit-tested without a store).
fn parse_identity_resolve(args: &[String]) -> Result<IdentityResolveArgs, (i32, String)> {
    let mut task = String::new();
    let mut outcome = String::new();
    let mut reason = String::new();
    let mut no_embedding = false;
    let mut url = None;
    let mut ns = None;
    let mut db_name = None;
    let mut user = None;
    let mut pass = None;
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = |i: &mut usize, name: &str| -> Result<String, (i32, String)> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| (2, format!("{name} requires a value")))
        };
        match flag {
            "--task" => task = value(&mut i, "--task")?,
            "--outcome" => outcome = value(&mut i, "--outcome")?,
            "--reason" => reason = value(&mut i, "--reason")?,
            "--no-embedding" => no_embedding = true,
            "--url" => url = Some(value(&mut i, "--url")?),
            "--ns" => ns = Some(value(&mut i, "--ns")?),
            "--db" => db_name = Some(value(&mut i, "--db")?),
            "--user" => user = Some(value(&mut i, "--user")?),
            "--pass" => pass = Some(value(&mut i, "--pass")?),
            other => return Err((2, format!("unknown identity resolve flag: {other}"))),
        }
        i += 1;
    }
    if task.trim().is_empty() {
        return Err((2, "--task <id> is required".to_string()));
    }
    if reason.trim().is_empty() {
        return Err((2, "--reason <text> is required".to_string()));
    }
    let outcome = ContinuationOutcome::parse(&outcome).ok_or_else(|| {
        (
            2,
            "--outcome must be continued|forked|ambiguous".to_string(),
        )
    })?;
    Ok(IdentityResolveArgs {
        task,
        outcome,
        reason,
        no_embedding,
        url,
        ns,
        db_name,
        user,
        pass,
    })
}

fn run_identity(args: &[String]) -> Result<(), (i32, String)> {
    if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{IDENTITY_HELP}");
        return Ok(());
    }
    match args.first().map(String::as_str) {
        Some("resolve") => run_identity_resolve(args),
        Some("undo") => run_identity_undo(args),
        Some(other) => Err((
            2,
            format!(
                "unknown identity command `{other}` (expected: ibis identity resolve ... | \
                 ibis identity undo ...)"
            ),
        )),
        None => Err((2, "identity command is required".to_string())),
    }
}

fn run_identity_resolve(args: &[String]) -> Result<(), (i32, String)> {
    let parsed = parse_identity_resolve(args)?;
    let cfg = Config::load();
    let url = parsed.url.clone().unwrap_or_else(|| cfg.db_url.clone());
    let ns = parsed
        .ns
        .clone()
        .unwrap_or_else(|| cfg.db_namespace.clone());
    let db_name = parsed
        .db_name
        .clone()
        .unwrap_or_else(|| cfg.db_database.clone());
    let user = parsed.user.clone().unwrap_or_else(|| cfg.db_user.clone());
    let pass = parsed
        .pass
        .clone()
        .unwrap_or_else(|| cfg.db_password.clone());
    let task = parsed.task.clone();
    let outcome = parsed.outcome;
    let reason = parsed.reason.clone();
    let no_embedding = parsed.no_embedding;
    let runtime =
        tokio::runtime::Runtime::new().map_err(|error| (1, format!("tokio runtime: {error}")))?;
    let report = runtime.block_on(async move {
        let exec = SurrealDbExecutor::connect(&url, &ns, &db_name, &user, &pass)
            .await
            .map_err(|error| format!("connect {url} (ns {ns}, db {db_name}): {error}"))?;
        let exec: Arc<dyn Executor> = Arc::new(exec);
        // WQ-13 B6.2: strict by default. The existing AI factory builds the
        // provider; a missing/failed embedding leaves the task queued because
        // `resolve_identity_task` embeds before claiming it.
        let (embedder, client) = if no_embedding {
            (None, None)
        } else {
            let sampling = Arc::new(crate::sampling::SamplingSessionRegistry::new());
            let assembly =
                crate::state::assemble_ai(&cfg, Some(exec.clone()), false, sampling).await;
            let client = assembly.client;
            if !client.is_embedding_functional() {
                return Err(
                    "no embedding provider is configured; fix the AI embedding settings or \
                     re-run with --no-embedding"
                        .to_string(),
                );
            }
            let embedder: Arc<dyn AIProvider> =
                Arc::new(crate::state::ClientAIAdapter(client.clone()));
            (Some(embedder), Some(client))
        };
        let store = DbTaskStore::new(exec.clone());
        let result = resolve_identity_task(
            exec.as_ref(),
            &store,
            &task,
            outcome,
            &reason,
            "identity_resolve",
            embedder,
            None,
        )
        .await;
        if let Some(client) = client {
            client.stop().await;
        }
        result
    });
    let report = report.map_err(|error| (1, error))?;
    let json =
        serde_json::to_string_pretty(&report).map_err(|error| (1, format!("report: {error}")))?;
    println!("{json}");
    Ok(())
}

struct IdentityUndoArgs {
    decision: String,
    reason: String,
    url: Option<String>,
    ns: Option<String>,
    db_name: Option<String>,
    user: Option<String>,
    pass: Option<String>,
}

/// Pure parser for `ibis identity undo` (unit-tested without a store).
fn parse_identity_undo(args: &[String]) -> Result<IdentityUndoArgs, (i32, String)> {
    let mut decision = String::new();
    let mut reason = String::new();
    let mut url = None;
    let mut ns = None;
    let mut db_name = None;
    let mut user = None;
    let mut pass = None;
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = |i: &mut usize, name: &str| -> Result<String, (i32, String)> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| (2, format!("{name} requires a value")))
        };
        match flag {
            "--decision" => decision = value(&mut i, "--decision")?,
            "--reason" => reason = value(&mut i, "--reason")?,
            "--url" => url = Some(value(&mut i, "--url")?),
            "--ns" => ns = Some(value(&mut i, "--ns")?),
            "--db" => db_name = Some(value(&mut i, "--db")?),
            "--user" => user = Some(value(&mut i, "--user")?),
            "--pass" => pass = Some(value(&mut i, "--pass")?),
            other => return Err((2, format!("unknown identity undo flag: {other}"))),
        }
        i += 1;
    }
    if decision.trim().is_empty() {
        return Err((2, "--decision <id> is required".to_string()));
    }
    if reason.trim().is_empty() {
        return Err((2, "--reason <text> is required".to_string()));
    }
    Ok(IdentityUndoArgs {
        decision,
        reason,
        url,
        ns,
        db_name,
        user,
        pass,
    })
}

fn run_identity_undo(args: &[String]) -> Result<(), (i32, String)> {
    let parsed = parse_identity_undo(args)?;
    let cfg = Config::load();
    let url = parsed.url.clone().unwrap_or_else(|| cfg.db_url.clone());
    let ns = parsed
        .ns
        .clone()
        .unwrap_or_else(|| cfg.db_namespace.clone());
    let db_name = parsed
        .db_name
        .clone()
        .unwrap_or_else(|| cfg.db_database.clone());
    let user = parsed.user.clone().unwrap_or_else(|| cfg.db_user.clone());
    let pass = parsed
        .pass
        .clone()
        .unwrap_or_else(|| cfg.db_password.clone());
    let decision = parsed.decision.clone();
    let reason = parsed.reason.clone();
    let runtime =
        tokio::runtime::Runtime::new().map_err(|error| (1, format!("tokio runtime: {error}")))?;
    let report = runtime.block_on(async move {
        let exec = SurrealDbExecutor::connect(&url, &ns, &db_name, &user, &pass)
            .await
            .map_err(|error| format!("connect {url} (ns {ns}, db {db_name}): {error}"))?;
        let exec: Arc<dyn Executor> = Arc::new(exec);
        let store = DbTaskStore::new(exec.clone());
        // The reversal fact is lexical by design: an operator can undo a bad
        // continuation even when the AI provider is down.
        undo_identity_decision(
            exec.as_ref(),
            &store,
            &decision,
            &reason,
            "identity_undo",
            None,
        )
        .await
    });
    let report = report.map_err(|error| (1, error))?;
    let json =
        serde_json::to_string_pretty(&report).map_err(|error| (1, format!("report: {error}")))?;
    println!("{json}");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identity_resolve_cli_parser_validates_the_surface() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let parsed = parse_identity_resolve(&args(&[
            "resolve",
            "--task",
            "task:abc",
            "--outcome",
            "continued",
            "--reason",
            "moved",
        ]))
        .expect("parse");
        assert_eq!(parsed.task, "task:abc");
        assert_eq!(parsed.outcome, ContinuationOutcome::Continued);
        assert_eq!(parsed.reason, "moved");
        assert!(!parsed.no_embedding, "embedding is strict by default");
        let parsed = parse_identity_resolve(&args(&[
            "resolve",
            "--task",
            "t",
            "--outcome",
            "continued",
            "--reason",
            "r",
            "--no-embedding",
        ]))
        .expect("parse");
        assert!(parsed.no_embedding);
        assert!(parse_identity_resolve(&args(&[
            "resolve",
            "--outcome",
            "continued",
            "--reason",
            "r"
        ]))
        .is_err());
        assert!(parse_identity_resolve(&args(&[
            "resolve",
            "--task",
            "t",
            "--outcome",
            "fused",
            "--reason",
            "r"
        ]))
        .is_err());
        assert!(parse_identity_resolve(&args(&[
            "resolve",
            "--task",
            "t",
            "--outcome",
            "continued",
            "--reason",
            " "
        ]))
        .is_err());
        assert!(parse_identity_resolve(&args(&[
            "resolve",
            "--task",
            "t",
            "--outcome",
            "continued",
            "--reason",
            "r",
            "--wat",
            "x"
        ]))
        .is_err());
        let parsed = parse_identity_resolve(&args(&[
            "resolve",
            "--task",
            "t",
            "--outcome",
            "forked",
            "--reason",
            "r",
            "--url",
            "ws://x",
            "--db",
            "d",
        ]))
        .expect("parse");
        assert_eq!(parsed.url.as_deref(), Some("ws://x"));
        assert_eq!(parsed.db_name.as_deref(), Some("d"));
    }

    #[test]
    fn identity_undo_cli_parser_validates_the_surface() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let parsed = parse_identity_undo(&args(&[
            "undo",
            "--decision",
            "task:abc",
            "--reason",
            "a false positive",
            "--db",
            "d",
        ]))
        .expect("parse");
        assert_eq!(parsed.decision, "task:abc");
        assert_eq!(parsed.reason, "a false positive");
        assert_eq!(parsed.db_name.as_deref(), Some("d"));
        assert!(parse_identity_undo(&args(&["undo", "--reason", "r"])).is_err());
        assert!(parse_identity_undo(&args(&["undo", "--decision", "d", "--reason", " "])).is_err());
        assert!(parse_identity_undo(&args(&[
            "undo",
            "--decision",
            "d",
            "--reason",
            "r",
            "--wat",
            "x"
        ]))
        .is_err());
        assert!(run_identity(&args(&["fuse"])).is_err());
    }
}
