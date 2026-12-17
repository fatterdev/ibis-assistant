//! WQ-13 C4 — recorded cross-scope conflict resolution (D3/D3a).
//!
//! Detection lives in `ibis_search::memory::scope::detect_scope_conflicts`
//! and is read-only: it returns the conflict set and the consolidation pass
//! enqueues one `memory_reflect` task per conflict. This module owns the
//! explicit resolution surface (`ibis memory conflict resolve`), the
//! `claim-id` write path (`supersedes` + `derived_from` through `add.rs`), the
//! F1-anchor propagation and the append-only undo. No MCP tool is added.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use serde::Serialize;
use serde_json::{json, Value as JsonValue};

use ibis_ai::AIProvider;
use ibis_core::config::Config;
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::ids::{format_record_id, is_repo_id, is_safe_record_id, record_id_to_plain};
use ibis_db::value::{Object, Value};
use ibis_optimization::tasks::{TaskParams, TaskPolicy, TaskStatus};
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::dynamics::surprise::{resolve_cluster_key, ClusterEvent, ClusterHints};
use ibis_search::memory::learning::{
    append_learning_event, append_learning_reversal, conflict_learning_event,
};
use ibis_search::rows;
use ibis_search::search::SearchService;
use ibis_search::ActorContext;

use crate::tasks::{CreateOutcome, DbTaskStore, NewTask, TaskRow, TaskStore};

/// The actor recorded when the CLI does not provide one.
pub const CONFLICT_RESOLVE_ACTOR: &str = "conflict_resolve";
/// The subject prefix of a cross-scope conflict task.
pub const CONFLICT_SUBJECT_PREFIX: &str = "conflict:";

/// The outcome a recorded conflict resolution applies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictOutcome {
    /// The winning claim; every other repo's claim is the loser.
    Claim(String),
    /// Explicit non-resolution: keep both claims, no supersession.
    KeepBoth,
    /// Leave the task queued; update the reason/evidence only.
    Defer,
}

impl ConflictOutcome {
    /// Parses `keep-both`, `defer`, or a canonical `memory:<ulid>` id.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        match value.to_lowercase().as_str() {
            "keep-both" => Some(Self::KeepBoth),
            "defer" => Some(Self::Defer),
            _ => canonical_memory_id(value).map(Self::Claim),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Claim(id) => id,
            Self::KeepBoth => "keep-both",
            Self::Defer => "defer",
        }
    }

    pub fn is_claim(&self) -> bool {
        matches!(self, Self::Claim(_))
    }
}

/// One applied resolution, ready to be reported.
#[derive(Debug, Clone, Serialize)]
pub struct ConflictResolutionReport {
    pub task: String,
    pub outcome: String,
    pub replayed: bool,
    pub scope: String,
    pub key: String,
    pub task_status: String,
    pub reason: String,
    pub winner: Option<String>,
    pub losers: Vec<String>,
    pub memories: Vec<String>,
    pub flagged: Vec<String>,
    pub reflections: Vec<String>,
}

/// One applied undo, ready to be reported.
#[derive(Debug, Clone, Serialize)]
pub struct ConflictUndoReport {
    pub task: String,
    pub replayed: bool,
    pub reason: String,
    pub resolution_memories: Vec<String>,
    pub memories: Vec<String>,
}

/// One claim decoded from the task evidence.
#[derive(Debug, Clone)]
struct ClaimRef {
    memory_id: String,
    owner_repo: String,
    kind: String,
    title: String,
}

/// One resolution memory to write (or already written on a retry).
#[derive(Debug, Clone)]
struct ResolutionMemorySpec {
    loser: String,
    kind: String,
    title: String,
    content: String,
    details: JsonValue,
    embedding: Vec<f64>,
}

#[derive(Debug, Clone, Default)]
struct Propagation {
    flagged: Vec<String>,
    reflections: Vec<String>,
}

fn canonical_memory_id(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || !is_safe_record_id(raw) {
        return None;
    }
    let (table, _) = raw.split_once(':')?;
    if table != "memory" {
        return None;
    }
    Some(format_record_id("memory", raw))
}

fn observed_at() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

fn short_memory_key(id: &str) -> String {
    let key = id
        .trim()
        .strip_prefix("memory:")
        .unwrap_or(id)
        .trim_matches(|c| c == '\u{27e8}' || c == '\u{27e9}');
    key.chars().take(8).collect()
}

fn resolution_details(
    kind: &str,
    scope: &str,
    key: &str,
    task: &str,
    winner: &str,
    loser: &str,
    reason: &str,
) -> JsonValue {
    let mut details = json!({
        "scope": scope,
        "conflict_key": key,
        "conflict_task": task,
        "conflict_winner": winner,
        "conflict_loser": loser,
        "conflict_reason": reason,
    });
    match kind.trim().to_lowercase().as_str() {
        "rule" => {
            details["enforcement"] = json!(format!("conflict resolution: {reason}"));
        }
        "constraint" => {
            details["applies_to"] = json!(scope);
        }
        _ => {}
    }
    details
}

fn undo_details(
    kind: &str,
    scope: &str,
    key: &str,
    task: &str,
    resolution: &str,
    reason: &str,
) -> JsonValue {
    let mut details = json!({
        "scope": scope,
        "conflict_key": key,
        "conflict_task": task,
        "conflict_undo_of": resolution,
        "conflict_reason": reason,
    });
    match kind.trim().to_lowercase().as_str() {
        "rule" => {
            details["enforcement"] = json!(format!("conflict resolution undone: {reason}"));
        }
        "constraint" => {
            details["applies_to"] = json!(scope);
        }
        _ => {}
    }
    details
}

async fn query_rows(db: &dyn Executor, sql: &str) -> Result<Vec<Object>, String> {
    let outcome = db
        .smart_query(sql, Vars::new())
        .await
        .map_err(|error| error.to_string())?;
    Ok(
        rows::object_rows(&rows::normalize_rows(&outcome).unwrap_or_default())
            .into_iter()
            .cloned()
            .collect(),
    )
}

async fn query_one(db: &dyn Executor, sql: &str) -> Result<Option<Object>, String> {
    Ok(query_rows(db, sql).await?.into_iter().next())
}

fn inline_memory_list<'a>(ids: impl Iterator<Item = &'a String>) -> Result<String, String> {
    let mut seen = BTreeSet::new();
    let mut rendered = Vec::new();
    for id in ids {
        let id = canonical_memory_id(id).ok_or_else(|| format!("invalid memory id {id:?}"))?;
        if seen.insert(id.clone()) {
            rendered.push(id);
        }
    }
    Ok(rendered.join(", "))
}

fn validate_conflict_task(row: &TaskRow) -> Result<(), String> {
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
            "task `{task_id}` is a cluster reflection, not a conflict decision"
        ));
    }
    let subject = params.decision_subject.as_deref().unwrap_or("").trim();
    if !subject.starts_with(CONFLICT_SUBJECT_PREFIX) {
        return Err(format!(
            "task `{task_id}` is not a conflict decision (decision_subject `{subject}`)"
        ));
    }
    let evidence = params.decision_evidence.as_deref().unwrap_or("").trim();
    if evidence.is_empty() {
        return Err(format!("task `{task_id}` has no decision_evidence"));
    }
    let parsed: JsonValue = serde_json::from_str(evidence)
        .map_err(|error| format!("task `{task_id}` decision_evidence is not JSON: {error}"))?;
    if parsed
        .get("scope")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return Err(format!("task `{task_id}` evidence has no scope"));
    }
    if parsed
        .get("key")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return Err(format!("task `{task_id}` evidence has no key"));
    }
    if !parsed.get("claims").is_some_and(JsonValue::is_array) {
        return Err(format!("task `{task_id}` evidence has no claims array"));
    }
    Ok(())
}

fn parse_claims(evidence: &JsonValue) -> Result<Vec<ClaimRef>, String> {
    let claims = evidence
        .get("claims")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "the conflict evidence has no claims".to_string())?;
    let mut parsed = Vec::new();
    let mut seen = BTreeSet::new();
    for claim in claims {
        let memory_id = claim
            .get("memory_id")
            .and_then(JsonValue::as_str)
            .and_then(canonical_memory_id)
            .ok_or_else(|| "a conflict claim has no valid memory_id".to_string())?;
        if !seen.insert(memory_id.clone()) {
            continue;
        }
        parsed.push(ClaimRef {
            memory_id,
            owner_repo: claim
                .get("owner_repo")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string(),
            kind: claim
                .get("kind")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string(),
            title: claim
                .get("title")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string(),
        });
    }
    Ok(parsed)
}

/// Resolves one queued conflict task and applies the recorded outcome.
///
/// The task is claimed with the E16 lease (queued -> running), the outcome is
/// applied idempotently, the resolution is written into
/// `decision_evidence.resolution`, and the task is finished. A completed task
/// with the same outcome is a replay; a different outcome errors; a running
/// task errors. `defer` updates the queued params and leaves the task queued.
pub async fn resolve_conflict_task(
    db: &Arc<dyn Executor>,
    store: &dyn TaskStore,
    task_id: &str,
    outcome: ConflictOutcome,
    reason: &str,
    actor: &str,
    embedder: Option<Arc<dyn AIProvider>>,
) -> Result<ConflictResolutionReport, String> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("--reason must not be empty".to_string());
    }
    let actor = if actor.trim().is_empty() {
        CONFLICT_RESOLVE_ACTOR
    } else {
        actor.trim()
    };
    let row = store
        .get(task_id)
        .await?
        .ok_or_else(|| format!("task `{task_id}` not found"))?;
    validate_conflict_task(&row)?;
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
    let scope = evidence
        .get("scope")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_string();
    let key = evidence
        .get("key")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_string();
    let claims = parse_claims(&evidence)?;
    let claims_value = evidence.get("claims").cloned().unwrap_or_else(|| json!([]));

    if row.status == TaskStatus::Completed.as_str() {
        let resolution = evidence
            .get("resolution")
            .ok_or_else(|| format!("completed conflict task `{task_id}` has no resolution"))?;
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
            &row, resolution, &scope, &key, reason, true,
        ));
    }
    if row.status != TaskStatus::Queued.as_str() {
        return Err(format!(
            "task `{task_id}` is `{}`; only a queued conflict task can be resolved",
            row.status
        ));
    }

    match &outcome {
        ConflictOutcome::Defer => {
            let previous = params.decision_reason.clone().unwrap_or_default();
            params.decision_reason = Some(format!("{previous} (deferred: {reason})"));
            evidence["resolution"] = json!({
                "outcome": "defer",
                "reason": reason,
                "actor": actor,
                "scope": scope,
                "task": record_id_to_plain(&row.id),
                "claims": claims_value,
                "timestamp": observed_at(),
                "task_status": "queued",
                "reversible_by": "none (still queued)",
                "undo": {
                    "action": "none",
                    "effect": "the task stays queued; no supersession, no propagation",
                },
            });
            params.decision_evidence = Some(evidence.to_string());
            update_task_params_queued(db.as_ref(), task_id, &params).await?;
            Ok(ConflictResolutionReport {
                task: record_id_to_plain(&row.id),
                outcome: outcome.as_str().to_string(),
                replayed: false,
                scope,
                key,
                task_status: TaskStatus::Queued.as_str().to_string(),
                reason: reason.to_string(),
                winner: None,
                losers: Vec::new(),
                memories: Vec::new(),
                flagged: Vec::new(),
                reflections: Vec::new(),
            })
        }
        ConflictOutcome::KeepBoth => {
            let resolution = json!({
                "outcome": "keep-both",
                "reason": reason,
                "actor": actor,
                "scope": scope,
                "task": record_id_to_plain(&row.id),
                "claims": claims_value,
                "timestamp": observed_at(),
                "reversible_by": "none (explicit non-resolution)",
                "undo": {
                    "action": "none",
                    "effect": "keep both claims; no supersession, no propagation",
                },
            });
            let owner = format!("conflict_resolve:{}", uuid::Uuid::new_v4().simple());
            let policy = TaskPolicy::default();
            let claimed = store
                .claim(task_id, &owner, &policy)
                .await?
                .ok_or_else(|| {
                    format!(
                        "task `{task_id}` is already running or terminal; retry after it settles"
                    )
                })?;
            let epoch = claimed.lease_epoch;
            evidence["resolution"] = resolution.clone();
            params.decision_reason = Some(reason.to_string());
            params.decision_evidence = Some(evidence.to_string());
            if !update_task_params_fenced(db.as_ref(), task_id, &owner, epoch, &params).await? {
                let _ = store.requeue(task_id, &owner, epoch).await;
                return Err(format!(
                    "task `{task_id}` lease was lost before the resolution could be recorded; \
                     retry is safe"
                ));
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
                    "task `{task_id}` finish was fenced; the resolution is recorded and a retry \
                     is safe"
                ));
            }
            Ok(ConflictResolutionReport {
                task: record_id_to_plain(&row.id),
                outcome: outcome.as_str().to_string(),
                replayed: false,
                scope,
                key,
                task_status: TaskStatus::Completed.as_str().to_string(),
                reason: reason.to_string(),
                winner: None,
                losers: Vec::new(),
                memories: Vec::new(),
                flagged: Vec::new(),
                reflections: Vec::new(),
            })
        }
        ConflictOutcome::Claim(winner) => {
            let winner_claim = claims
                .iter()
                .find(|claim| claim.memory_id == *winner)
                .ok_or_else(|| format!("`{winner}` is not one of the conflict task's claims"))?;
            let losers: Vec<&ClaimRef> = claims
                .iter()
                .filter(|claim| {
                    claim.memory_id != winner_claim.memory_id
                        && claim.owner_repo != winner_claim.owner_repo
                })
                .collect();
            if losers.is_empty() {
                return Err(format!(
                    "`{winner}` is the only claim from its owner repo; there is no losing claim"
                ));
            }

            // Compute every embedding before claiming the task: a provider
            // failure leaves the task queued and writes nothing (B6.2 strict
            // CLI contract).
            let specs = build_resolution_specs(
                winner_claim,
                &losers,
                &scope,
                &key,
                &record_id_to_plain(&row.id),
                reason,
                embedder.as_deref(),
            )
            .await?;
            let mut existing: HashMap<String, String> = HashMap::new();
            for spec in &specs {
                if let Some(id) =
                    find_resolution_memory(db.as_ref(), &record_id_to_plain(&row.id), &spec.loser)
                        .await?
                {
                    existing.insert(spec.loser.clone(), id);
                }
            }

            let owner = format!("conflict_resolve:{}", uuid::Uuid::new_v4().simple());
            let policy = TaskPolicy::default();
            let claimed = store
                .claim(task_id, &owner, &policy)
                .await?
                .ok_or_else(|| {
                    format!(
                        "task `{task_id}` is already running or terminal; retry after it settles"
                    )
                })?;
            let epoch = claimed.lease_epoch;

            let applied = apply_claim_resolution(
                db,
                store,
                &specs,
                &existing,
                winner_claim,
                &claims,
                &scope,
                &key,
                &record_id_to_plain(&row.id),
                actor,
                embedder,
            )
            .await;
            let (memories, propagation) = match applied {
                Ok(applied) => applied,
                Err(error) => {
                    let _ = store.requeue(task_id, &owner, epoch).await;
                    return Err(error);
                }
            };
            tracing::info!(
                target: "conflict_resolution",
                task = %record_id_to_plain(&row.id),
                scope = %scope,
                key = %key,
                winner = %winner,
                memories = memories.len(),
                flagged = propagation.flagged.len(),
                reflections = propagation.reflections.len(),
                "conflict_resolution"
            );
            evidence["resolution"] = json!({
                "outcome": winner,
                "reason": reason,
                "actor": actor,
                "scope": scope,
                "task": record_id_to_plain(&row.id),
                "claims": claims_value,
                "winner": winner,
                "losers": losers.iter().map(|claim| claim.memory_id.clone()).collect::<Vec<_>>(),
                "memories": memories,
                "timestamp": observed_at(),
                "reversible_by": format!(
                    "ibis memory conflict undo --task {} --reason <text>",
                    record_id_to_plain(&row.id)
                ),
                "undo": {
                    "action": "write a reversal memory that supersedes each resolution memory with keep-both/the previous claim",
                    "effect": "keep both claims; the original resolution row is never rewritten",
                    "resolution_memories": memories,
                },
                "propagation": {
                    "flagged": propagation.flagged,
                    "reflections": propagation.reflections,
                },
            });
            params.decision_reason = Some(reason.to_string());
            params.decision_evidence = Some(evidence.to_string());
            if !update_task_params_fenced(db.as_ref(), task_id, &owner, epoch, &params).await? {
                let _ = store.requeue(task_id, &owner, epoch).await;
                return Err(format!(
                    "task `{task_id}` lease was lost before the resolution could be recorded; \
                     retry is safe (the resolution memories are idempotent)"
                ));
            }
            // WQ-13 C3: the resolution overturns the detector's quiet proposal
            // (`proposed_winner`) when it names a different claim. The event is
            // appended, never written over the detection evidence; a learning
            // failure is logged and never changes the resolution or the task
            // status.
            if let Some(original) = evidence
                .get("proposed_winner")
                .and_then(JsonValue::as_str)
                .map(str::to_string)
            {
                if let Some(event) = conflict_learning_event(
                    &record_id_to_plain(&row.id),
                    params.decision_subject.as_deref().unwrap_or(""),
                    &original,
                    winner,
                    &evidence,
                    actor,
                    reason,
                    observed_at(),
                ) {
                    if let Err(error) = append_learning_event(db.as_ref(), &event).await {
                        tracing::warn!(
                            target: "conflict_resolution",
                            task = %record_id_to_plain(&row.id),
                            "learning_event_failed: {error}"
                        );
                    }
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
                    "task `{task_id}` finish was fenced; the resolution is recorded and a retry \
                     is safe"
                ));
            }
            let resolution = evidence
                .get("resolution")
                .cloned()
                .unwrap_or_else(|| json!({}));
            Ok(report_from_resolution(
                &row,
                &resolution,
                &scope,
                &key,
                reason,
                false,
            ))
        }
    }
}

async fn build_resolution_specs(
    winner: &ClaimRef,
    losers: &[&ClaimRef],
    scope: &str,
    key: &str,
    task_id: &str,
    reason: &str,
    embedder: Option<&dyn AIProvider>,
) -> Result<Vec<ResolutionMemorySpec>, String> {
    let embedder = embedder.ok_or_else(|| {
        "no embedding provider is configured; fix the AI embedding settings".to_string()
    })?;
    let mut specs = Vec::new();
    for loser in losers {
        let title = format!(
            "Conflict resolution: {} (supersedes {})",
            loser.title.trim(),
            short_memory_key(&loser.memory_id)
        );
        let content = format!(
            "Conflict resolution for scope {scope}, key {key:?} (kind {}): {} supersedes {}. \
             Reason: {reason}. Recorded by the conflict resolver at {}. This resolution is \
             reversible: ibis memory conflict undo --task {task_id} --reason <text>.",
            loser.kind,
            winner.memory_id,
            loser.memory_id,
            chrono::Utc::now().to_rfc3339()
        );
        let details = resolution_details(
            &loser.kind,
            scope,
            key,
            task_id,
            &winner.memory_id,
            &loser.memory_id,
            reason,
        );
        let embedding: Vec<f64> = embedder
            .embed_text(&content)
            .await
            .map_err(|error| format!("embedding failed for the resolution memory: {error}"))?
            .into_iter()
            .map(f64::from)
            .collect();
        if embedding.is_empty() {
            return Err("the embedding provider returned an empty vector".to_string());
        }
        specs.push(ResolutionMemorySpec {
            loser: loser.memory_id.clone(),
            kind: loser.kind.clone(),
            title,
            content,
            details,
            embedding,
        });
    }
    Ok(specs)
}

#[allow(clippy::too_many_arguments)]
async fn apply_claim_resolution(
    db: &Arc<dyn Executor>,
    store: &dyn TaskStore,
    specs: &[ResolutionMemorySpec],
    existing: &HashMap<String, String>,
    winner: &ClaimRef,
    claims: &[ClaimRef],
    scope: &str,
    key: &str,
    task_id: &str,
    actor: &str,
    embedder: Option<Arc<dyn AIProvider>>,
) -> Result<(Vec<String>, Propagation), String> {
    let service = SearchService::new(Some(db.clone()), embedder);
    let mut memories = Vec::new();
    for spec in specs {
        if let Some(id) = existing.get(&spec.loser) {
            memories.push(id.clone());
            continue;
        }
        let mut params = AddMemoryParams {
            project_name: winner.owner_repo.clone(),
            kind: spec.kind.clone(),
            title: spec.title.clone(),
            content: spec.content.clone(),
            status: "current".to_string(),
            confidence: Some(0.9),
            visibility: "team".to_string(),
            owner: actor.to_string(),
            actor: actor.to_string(),
            tags: vec!["conflict-resolution".to_string()],
            derived_from: vec![winner.memory_id.clone()],
            supersedes: spec.loser.clone(),
            details: Some(spec.details.clone()),
            embedding: spec.embedding.clone(),
            provenance_tool: "ibis memory conflict resolve".to_string(),
            dynamics: false,
            ..Default::default()
        };
        let id = service
            .add_memory(&ActorContext::LOCAL, &mut params)
            .await
            .map_err(|error| format!("write resolution memory for {}: {error}", spec.loser))?;
        memories.push(id);
    }

    let conflict_claims: BTreeSet<String> =
        claims.iter().map(|claim| claim.memory_id.clone()).collect();
    let resolution_memories: BTreeSet<String> = memories.iter().cloned().collect();
    let mut propagation = Propagation::default();
    for spec in specs {
        let partial = propagate_dependents(
            db,
            store,
            &spec.loser,
            &winner.memory_id,
            &conflict_claims,
            &resolution_memories,
            scope,
            key,
            task_id,
        )
        .await?;
        propagation.flagged.extend(partial.flagged);
        propagation.reflections.extend(partial.reflections);
    }
    propagation.flagged.sort();
    propagation.flagged.dedup();
    propagation.reflections.sort();
    propagation.reflections.dedup();
    Ok((memories, propagation))
}

#[allow(clippy::too_many_arguments)]
async fn propagate_dependents(
    db: &Arc<dyn Executor>,
    store: &dyn TaskStore,
    loser: &str,
    winner: &str,
    conflict_claims: &BTreeSet<String>,
    resolution_memories: &BTreeSet<String>,
    scope: &str,
    key: &str,
    task_id: &str,
) -> Result<Propagation, String> {
    let Some(loser_row) =
        query_one(db.as_ref(), &format!("SELECT anchor_hash FROM {loser};")).await?
    else {
        return Err(format!("losing claim {loser} not found"));
    };
    let anchor = rows::scalar_string(rows::field(&loser_row, "anchor_hash"))
        .trim()
        .to_string();

    let mut candidates: BTreeSet<String> = BTreeSet::new();
    for row in query_rows(
        db.as_ref(),
        &format!("SELECT in AS memory_id FROM derived_from WHERE out = {loser};"),
    )
    .await?
    {
        let id = rows::record_id(rows::field(&row, "memory_id"));
        if !id.is_empty() {
            candidates.insert(id);
        }
    }
    if !anchor.is_empty() {
        let mut vars = Vars::new();
        vars.insert("anchor".into(), Value::from_t(anchor.as_str()));
        let outcome = db
            .smart_query(
                "SELECT id AS memory_id FROM memory WHERE anchor_hash = $anchor \
                 AND status = 'current';",
                vars,
            )
            .await
            .map_err(|error| format!("query anchor dependents: {error}"))?;
        for row in rows::object_rows(&rows::normalize_rows(&outcome).unwrap_or_default()) {
            let id = rows::record_id(rows::field(row, "memory_id"));
            if !id.is_empty() {
                candidates.insert(id);
            }
        }
    }
    candidates.retain(|id| {
        id != loser
            && id != winner
            && !conflict_claims.contains(id)
            && !resolution_memories.contains(id)
    });
    if candidates.is_empty() {
        return Ok(Propagation::default());
    }

    let list = inline_memory_list(candidates.iter())?;
    let rows = query_rows(
        db.as_ref(),
        &format!(
            "SELECT id, project, kind, visibility, owner, momentum_acc, structural_state, \
             provenance.source_path AS source_path FROM memory WHERE id IN [{list}] \
             AND status = 'current';"
        ),
    )
    .await?;
    let mut to_mark = Vec::new();
    let mut reflection_rows = Vec::new();
    for row in &rows {
        let id = format_record_id("memory", &rows::record_id(rows::field(row, "id")));
        let state = rows::scalar_string(rows::field(row, "structural_state"))
            .trim()
            .to_lowercase();
        if state == "changed" {
            // Already flagged by an earlier propagation or the C1 pass: the
            // existing state is the record, no second reflection.
            continue;
        }
        to_mark.push(id);
        reflection_rows.push(row.clone());
    }
    if to_mark.is_empty() {
        return Ok(Propagation::default());
    }
    let marked = ibis_search::memory::scope::mark_structurally_changed(db.as_ref(), &to_mark)
        .await
        .map_err(|error| format!("mark dependent memories structurally changed: {error}"))?;
    tracing::debug!(
        target: "conflict_resolution",
        scope = %scope,
        key = %key,
        task = %task_id,
        loser = %loser,
        candidates = to_mark.len(),
        marked,
        "conflict_propagation"
    );

    let mut reflections = Vec::new();
    for row in &reflection_rows {
        let project = format_record_id("repo", &rows::record_id(rows::field(row, "project")));
        if !is_repo_id(&project) {
            continue;
        }
        let path = rows::scalar_string(rows::field(row, "source_path"))
            .trim()
            .to_string();
        let hints = ClusterHints {
            project: project.clone(),
            visibility: rows::scalar_string(rows::field(row, "visibility")),
            owner: rows::scalar_string(rows::field(row, "owner")),
            kind: rows::scalar_string(rows::field(row, "kind")),
            path: (!path.is_empty()).then_some(path),
            ..Default::default()
        };
        let Some(cluster) = resolve_cluster_key(ClusterEvent::Memory, &hints) else {
            continue;
        };
        let cluster_id = cluster.record_id();
        let new = NewTask::memory_reflect(
            &project,
            &cluster_id,
            None,
            Some(rows::numeric_float(rows::field(row, "momentum_acc"))),
            "conflict_resolution",
        )
        .map_err(|error| format!("build dependent reflection task: {error}"))?;
        match store.create_or_get(new).await? {
            CreateOutcome::Created(task) | CreateOutcome::Existing(task) => {
                reflections.push(record_id_to_plain(&task.id));
            }
        }
    }
    reflections.sort();
    reflections.dedup();
    Ok(Propagation {
        flagged: to_mark,
        reflections,
    })
}

async fn find_resolution_memory(
    db: &dyn Executor,
    task: &str,
    loser: &str,
) -> Result<Option<String>, String> {
    let mut vars = Vars::new();
    vars.insert("task".into(), Value::from_t(task));
    vars.insert("loser".into(), Value::from_t(loser));
    let outcome = db
        .smart_query(
            "SELECT id FROM memory WHERE details.conflict_task = $task \
             AND details.conflict_loser = $loser LIMIT 1;",
            vars,
        )
        .await
        .map_err(|error| format!("find resolution memory: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&rows)
        .into_iter()
        .next()
        .map(|row| format_record_id("memory", &rows::record_id(rows::field(row, "id"))))
        .filter(|id| !id.is_empty()))
}

async fn find_undo_memory(db: &dyn Executor, resolution: &str) -> Result<Option<String>, String> {
    let mut vars = Vars::new();
    vars.insert("resolution".into(), Value::from_t(resolution));
    let outcome = db
        .smart_query(
            "SELECT id FROM memory WHERE details.conflict_undo_of = $resolution LIMIT 1;",
            vars,
        )
        .await
        .map_err(|error| format!("find undo memory: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&rows)
        .into_iter()
        .next()
        .map(|row| format_record_id("memory", &rows::record_id(rows::field(row, "id"))))
        .filter(|id| !id.is_empty()))
}

/// Writes the append-only reversal of a completed `claim-id` resolution.
///
/// A new memory of the resolution memory's kind supersedes each resolution
/// memory with a keep-both/previous-claim reversal fact. The task row's
/// `decision_evidence.resolution` is never rewritten and the resolution
/// memory's content/edges are preserved; the existing supersession path only
/// changes its status to `superseded`. A second undo is a replay.
pub async fn undo_conflict_resolution(
    db: &Arc<dyn Executor>,
    store: &dyn TaskStore,
    task_id: &str,
    reason: &str,
    actor: &str,
    embedder: Option<Arc<dyn AIProvider>>,
) -> Result<ConflictUndoReport, String> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("--reason must not be empty".to_string());
    }
    let actor = if actor.trim().is_empty() {
        CONFLICT_RESOLVE_ACTOR
    } else {
        actor.trim()
    };
    let row = store
        .get(task_id)
        .await?
        .ok_or_else(|| format!("task `{task_id}` not found"))?;
    validate_conflict_task(&row)?;
    if row.status != TaskStatus::Completed.as_str() {
        return Err(format!(
            "task `{task_id}` is `{}`; only a completed conflict resolution can be undone",
            row.status
        ));
    }
    let params = row
        .params
        .clone()
        .ok_or_else(|| format!("task `{task_id}` has no params"))?;
    let evidence: JsonValue = serde_json::from_str(
        params
            .decision_evidence
            .as_deref()
            .ok_or_else(|| format!("task `{task_id}` has no decision_evidence"))?,
    )
    .map_err(|error| format!("task `{task_id}` decision_evidence is not JSON: {error}"))?;
    let resolution = evidence
        .get("resolution")
        .ok_or_else(|| format!("task `{task_id}` has no recorded resolution"))?;
    let outcome = resolution
        .get("outcome")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    if outcome == "keep-both" || outcome == "defer" {
        return Err(format!(
            "task `{task_id}` recorded `{outcome}`, not a claim-id resolution; there is nothing \
             to undo"
        ));
    }
    let scope = resolution
        .get("scope")
        .and_then(JsonValue::as_str)
        .or_else(|| evidence.get("scope").and_then(JsonValue::as_str))
        .unwrap_or("")
        .to_string();
    let key = evidence
        .get("key")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_string();
    let resolution_memories: Vec<String> = resolution
        .get("memories")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(JsonValue::as_str)
                .filter_map(canonical_memory_id)
                .collect()
        })
        .unwrap_or_default();
    if resolution_memories.is_empty() {
        return Err(format!(
            "task `{task_id}` resolution record has no resolution memory"
        ));
    }

    let service = SearchService::new(Some(db.clone()), embedder.clone());
    let provider = embedder.as_deref().ok_or_else(|| {
        "no embedding provider is configured; fix the AI embedding settings".to_string()
    })?;
    let mut memories = Vec::new();
    let mut replayed = true;
    for resolution_id in &resolution_memories {
        if let Some(existing) = find_undo_memory(db.as_ref(), resolution_id).await? {
            memories.push(existing);
            continue;
        }
        replayed = false;
        let Some(resolution_row) = query_one(
            db.as_ref(),
            &format!("SELECT kind, project, title, details.scope AS scope FROM {resolution_id};"),
        )
        .await?
        else {
            return Err(format!("resolution memory {resolution_id} not found"));
        };
        let kind = rows::scalar_string(rows::field(&resolution_row, "kind"))
            .trim()
            .to_string();
        if kind.is_empty() {
            return Err(format!("resolution memory {resolution_id} has no kind"));
        }
        let project = format_record_id(
            "repo",
            &rows::record_id(rows::field(&resolution_row, "project")),
        );
        if !is_repo_id(&project) {
            return Err(format!(
                "resolution memory {resolution_id} has no assigned owner repo"
            ));
        }
        let detail_scope = rows::scalar_string(rows::field(&resolution_row, "scope"))
            .trim()
            .to_string();
        let scope = if detail_scope.is_empty() {
            scope.clone()
        } else {
            detail_scope
        };
        let title = format!(
            "Conflict resolution undone: {}",
            rows::scalar_string(rows::field(&resolution_row, "title")).trim()
        );
        let content = format!(
            "Undo of conflict resolution {resolution_id} for scope {scope}, key {key:?}: keep \
             both claims / restore the previous claim. Reason: {reason}. Recorded by {actor} at \
             {}. The original resolution row is preserved; this reversal supersedes it.",
            chrono::Utc::now().to_rfc3339()
        );
        let details = undo_details(&kind, &scope, &key, task_id, resolution_id, reason);
        let embedding: Vec<f64> = provider
            .embed_text(&content)
            .await
            .map_err(|error| format!("embedding failed for the undo memory: {error}"))?
            .into_iter()
            .map(f64::from)
            .collect();
        if embedding.is_empty() {
            return Err("the embedding provider returned an empty vector".to_string());
        }
        let mut add = AddMemoryParams {
            project_name: project,
            kind,
            title,
            content,
            status: "current".to_string(),
            confidence: Some(0.9),
            visibility: "team".to_string(),
            owner: actor.to_string(),
            actor: actor.to_string(),
            tags: vec![
                "conflict-resolution".to_string(),
                "conflict-undo".to_string(),
            ],
            derived_from: vec![resolution_id.clone()],
            supersedes: resolution_id.clone(),
            details: Some(details),
            embedding,
            provenance_tool: "ibis memory conflict undo".to_string(),
            dynamics: false,
            ..Default::default()
        };
        let id = service
            .add_memory(&ActorContext::LOCAL, &mut add)
            .await
            .map_err(|error| format!("write undo memory for {resolution_id}: {error}"))?;
        memories.push(id);
    }
    // WQ-13 C3: the undo appends the inverse learning fact; the original event
    // is never deleted or rewritten. A learning failure is logged and never
    // changes the undo.
    if let Err(error) = append_learning_reversal(
        db.as_ref(),
        &record_id_to_plain(&row.id),
        reason,
        actor,
        observed_at(),
    )
    .await
    {
        tracing::warn!(
            target: "conflict_resolution",
            task = %record_id_to_plain(&row.id),
            "learning_reversal_failed: {error}"
        );
    }
    Ok(ConflictUndoReport {
        task: record_id_to_plain(&row.id),
        replayed,
        reason: reason.to_string(),
        resolution_memories,
        memories,
    })
}

/// True when a completed conflict task for `subject` recorded `keep-both`.
///
/// The explicit non-resolution is an acknowledgement: the detection caller
/// skips re-queueing the same subject while the claims are still current.
pub async fn conflict_kept_both(db: &dyn Executor, subject: &str) -> Result<bool, String> {
    let mut vars = Vars::new();
    vars.insert("subject".into(), Value::from_t(subject));
    let outcome = db
        .smart_query(
            "SELECT params FROM task WHERE kind = 'memory_reflect' AND status = 'completed' \
             AND params.decision_subject = $subject;",
            vars,
        )
        .await
        .map_err(|error| error.to_string())?;
    for row in rows::object_rows(&rows::normalize_rows(&outcome).unwrap_or_default()) {
        let Value::Object(params) = rows::field(row, "params") else {
            continue;
        };
        let Some(Value::String(evidence)) = params.get("decision_evidence") else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<JsonValue>(evidence) else {
            continue;
        };
        if parsed
            .get("resolution")
            .and_then(|resolution| resolution.get("outcome"))
            .and_then(JsonValue::as_str)
            == Some("keep-both")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn report_from_resolution(
    row: &TaskRow,
    resolution: &JsonValue,
    scope: &str,
    key: &str,
    reason: &str,
    replayed: bool,
) -> ConflictResolutionReport {
    let strings = |value: Option<&JsonValue>| -> Vec<String> {
        value
            .and_then(JsonValue::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(JsonValue::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let propagation = resolution.get("propagation");
    ConflictResolutionReport {
        task: record_id_to_plain(&row.id),
        outcome: resolution
            .get("outcome")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string(),
        replayed,
        scope: scope.to_string(),
        key: key.to_string(),
        task_status: TaskStatus::Completed.as_str().to_string(),
        reason: resolution
            .get("reason")
            .and_then(JsonValue::as_str)
            .unwrap_or(reason)
            .to_string(),
        winner: resolution
            .get("winner")
            .and_then(JsonValue::as_str)
            .map(str::to_string),
        losers: strings(resolution.get("losers")),
        memories: strings(resolution.get("memories")),
        flagged: strings(propagation.and_then(|value| value.get("flagged"))),
        reflections: strings(propagation.and_then(|value| value.get("reflections"))),
    }
}

async fn update_task_params_queued(
    db: &dyn Executor,
    task_id: &str,
    params: &TaskParams,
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
        .map_err(|error| format!("update conflict task params: {error}"))?;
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
    params: &TaskParams,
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
        .map_err(|error| format!("update conflict task params: {error}"))?;
    Ok(!rows::normalize_rows(&outcome)
        .unwrap_or_default()
        .is_empty())
}

// ─────────────────────────────────────────────────────────────────────────
// WQ-13 C4 — in-process `ibis memory conflict ...` surface (no MCP tool)
// ─────────────────────────────────────────────────────────────────────────

const CONFLICT_HELP: &str = "\
ibis memory conflict resolve --task <id> --outcome <claim-id|keep-both|defer> --reason <text>
  [--url <ws>] [--ns <ns>] [--db <db>] [--user <user>] [--pass <pass>]
ibis memory conflict undo --task <id> --reason <text>
  [--url <ws>] [--ns <ns>] [--db <db>] [--user <user>] [--pass <pass>]

Resolves a recorded cross-scope conflict (D3/D3a) on the configured store.
No MCP tool is added: this is an in-process administrative command. The
resolution memory is embedded with the configured provider; a missing provider
fails before the task is claimed, so the task stays queued. The undo appends a
new reversal memory that supersedes the resolution memory; the original
resolution row is never rewritten.
";

struct ConflictCliArgs {
    task: String,
    outcome: Option<ConflictOutcome>,
    reason: String,
    url: Option<String>,
    ns: Option<String>,
    db_name: Option<String>,
    user: Option<String>,
    pass: Option<String>,
}

fn parse_conflict_args(
    args: &[String],
    require_outcome: bool,
) -> Result<ConflictCliArgs, (i32, String)> {
    let mut task = String::new();
    let mut outcome = None;
    let mut reason = String::new();
    let mut url = None;
    let mut ns = None;
    let mut db_name = None;
    let mut user = None;
    let mut pass = None;
    let mut i = 0;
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
            "--outcome" if require_outcome => {
                let raw = value(&mut i, "--outcome")?;
                outcome = Some(ConflictOutcome::parse(&raw).ok_or_else(|| {
                    (
                        2,
                        "--outcome must be a memory claim id, keep-both or defer".to_string(),
                    )
                })?);
            }
            "--reason" => reason = value(&mut i, "--reason")?,
            "--url" => url = Some(value(&mut i, "--url")?),
            "--ns" => ns = Some(value(&mut i, "--ns")?),
            "--db" => db_name = Some(value(&mut i, "--db")?),
            "--user" => user = Some(value(&mut i, "--user")?),
            "--pass" => pass = Some(value(&mut i, "--pass")?),
            other => return Err((2, format!("unknown memory conflict flag: {other}"))),
        }
        i += 1;
    }
    if task.trim().is_empty() {
        return Err((2, "--task <id> is required".to_string()));
    }
    if reason.trim().is_empty() {
        return Err((2, "--reason <text> is required".to_string()));
    }
    if require_outcome && outcome.is_none() {
        return Err((
            2,
            "--outcome <claim-id|keep-both|defer> is required".to_string(),
        ));
    }
    Ok(ConflictCliArgs {
        task,
        outcome,
        reason,
        url,
        ns,
        db_name,
        user,
        pass,
    })
}

/// CLI entry: prints errors on stderr and returns the process exit code
/// (0 = applied/replayed, 1 = store/validation failure, 2 = usage).
pub fn run_conflict_cli(args: &[String]) -> i32 {
    match run_conflict(args) {
        Ok(()) => 0,
        Err((code, message)) => {
            eprintln!("memory conflict: {message}");
            code
        }
    }
}

fn run_conflict(args: &[String]) -> Result<(), (i32, String)> {
    if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{CONFLICT_HELP}");
        return Ok(());
    }
    let command = args[0].clone();
    let parsed = match command.as_str() {
        "resolve" => parse_conflict_args(&args[1..], true)?,
        "undo" => parse_conflict_args(&args[1..], false)?,
        other => {
            return Err((
                2,
                format!("unknown memory conflict command `{other}` (expected: resolve|undo)"),
            ))
        }
    };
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
    let outcome = parsed.outcome.clone();
    let reason = parsed.reason.clone();
    let runtime =
        tokio::runtime::Runtime::new().map_err(|error| (1, format!("tokio runtime: {error}")))?;
    let report = runtime.block_on(async move {
        let exec = SurrealDbExecutor::connect(&url, &ns, &db_name, &user, &pass)
            .await
            .map_err(|error| format!("connect {url} (ns {ns}, db {db_name}): {error}"))?;
        let exec: Arc<dyn Executor> = Arc::new(exec);
        let sampling = Arc::new(crate::sampling::SamplingSessionRegistry::new());
        let assembly = crate::state::assemble_ai(&cfg, Some(exec.clone()), false, sampling).await;
        let client = assembly.client;
        if !client.is_embedding_functional() {
            return Err(
                "no embedding provider is configured; fix the AI embedding settings".to_string(),
            );
        }
        let embedder: Arc<dyn AIProvider> = Arc::new(crate::state::ClientAIAdapter(client.clone()));
        let store = DbTaskStore::new(exec.clone());
        let result = match command.as_str() {
            "resolve" => {
                let outcome =
                    outcome.ok_or_else(|| "--outcome is required for resolve".to_string())?;
                resolve_conflict_task(
                    &exec,
                    &store,
                    &task,
                    outcome,
                    &reason,
                    CONFLICT_RESOLVE_ACTOR,
                    Some(embedder),
                )
                .await
                .and_then(|report| {
                    serde_json::to_string_pretty(&report)
                        .map_err(|error| format!("report: {error}"))
                })
            }
            "undo" => undo_conflict_resolution(
                &exec,
                &store,
                &task,
                &reason,
                CONFLICT_RESOLVE_ACTOR,
                Some(embedder),
            )
            .await
            .and_then(|report| {
                serde_json::to_string_pretty(&report).map_err(|error| format!("report: {error}"))
            }),
            _ => Err("unknown memory conflict command".to_string()),
        };
        client.stop().await;
        result
    });
    let json = report.map_err(|error| (1, error))?;
    println!("{json}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn conflict_outcome_parses_claim_keep_both_and_defer() {
        assert_eq!(
            ConflictOutcome::parse("memory:⟨mem_abc⟩"),
            Some(ConflictOutcome::Claim("memory:⟨mem_abc⟩".to_string()))
        );
        assert_eq!(
            ConflictOutcome::parse("memory:mem_abc"),
            Some(ConflictOutcome::Claim("memory:⟨mem_abc⟩".to_string()))
        );
        assert_eq!(
            ConflictOutcome::parse("keep-both"),
            Some(ConflictOutcome::KeepBoth)
        );
        assert_eq!(
            ConflictOutcome::parse("defer"),
            Some(ConflictOutcome::Defer)
        );
        assert_eq!(ConflictOutcome::parse("repo:other"), None);
        assert_eq!(ConflictOutcome::parse("claim-id"), None);
    }

    #[test]
    fn resolve_parser_validates_the_surface() {
        let parsed = parse_conflict_args(
            &args(&[
                "--task",
                "task:abc",
                "--outcome",
                "keep-both",
                "--reason",
                "explicit non-resolution",
            ]),
            true,
        )
        .expect("parse");
        assert_eq!(parsed.task, "task:abc");
        assert_eq!(parsed.outcome, Some(ConflictOutcome::KeepBoth));
        assert_eq!(parsed.reason, "explicit non-resolution");
        assert!(parse_conflict_args(&args(&["--outcome", "defer"]), true).is_err());
        assert!(parse_conflict_args(
            &args(&["--task", "t", "--outcome", "defer", "--reason", " "]),
            true
        )
        .is_err());
        assert!(parse_conflict_args(
            &args(&["--task", "t", "--outcome", "fused", "--reason", "r"]),
            true
        )
        .is_err());
        assert!(parse_conflict_args(
            &args(&[
                "--task",
                "t",
                "--outcome",
                "defer",
                "--reason",
                "r",
                "--wat",
                "x"
            ]),
            true
        )
        .is_err());
    }

    #[test]
    fn undo_parser_rejects_outcome_and_accepts_store_overrides() {
        let parsed = parse_conflict_args(
            &args(&[
                "--task", "t", "--reason", "revert", "--url", "ws://x", "--db", "d",
            ]),
            false,
        )
        .expect("parse");
        assert_eq!(parsed.url.as_deref(), Some("ws://x"));
        assert_eq!(parsed.db_name.as_deref(), Some("d"));
        assert!(parse_conflict_args(
            &args(&["--task", "t", "--reason", "r", "--outcome", "defer"]),
            false
        )
        .is_err());
    }

    #[test]
    fn resolution_details_carry_the_kind_required_key() {
        let decision = resolution_details(
            "decision",
            "scope:⟨s⟩",
            "use postgres",
            "task:⟨t⟩",
            "memory:⟨w⟩",
            "memory:⟨l⟩",
            "authority",
        );
        assert_eq!(decision["scope"], "scope:⟨s⟩");
        assert_eq!(decision["conflict_loser"], "memory:⟨l⟩");
        assert!(decision.get("enforcement").is_none());

        let rule = resolution_details(
            "rule",
            "scope:⟨s⟩",
            "use postgres",
            "task:⟨t⟩",
            "memory:⟨w⟩",
            "memory:⟨l⟩",
            "authority",
        );
        assert!(rule["enforcement"]
            .as_str()
            .unwrap_or_default()
            .contains("conflict resolution"));

        let constraint = resolution_details(
            "constraint",
            "scope:⟨s⟩",
            "use postgres",
            "task:⟨t⟩",
            "memory:⟨w⟩",
            "memory:⟨l⟩",
            "authority",
        );
        assert_eq!(constraint["applies_to"], "scope:⟨s⟩");
    }

    #[test]
    fn conflict_evidence_validation_rejects_non_conflict_tasks() {
        let now = surrealdb::types::Datetime::from(chrono::Utc::now());
        let row =
            |kind: &str, subject: Option<&str>, cluster: Option<&str>, evidence: &str| TaskRow {
                id: surrealdb::types::RecordId {
                    table: "task".into(),
                    key: surrealdb::types::RecordIdKey::String("a".repeat(32)),
                },
                kind: kind.to_string(),
                status: "queued".to_string(),
                project: Some("scope:⟨s⟩".to_string()),
                params: Some(TaskParams {
                    max_items: 1,
                    max_llm_summaries: 0,
                    mode: "memory_reflect".to_string(),
                    agent: None,
                    momentum_acc: None,
                    cluster_id: cluster.map(str::to_string),
                    invariant_id: None,
                    similarity_min: None,
                    decision_subject: subject.map(str::to_string),
                    decision_reason: Some("r".to_string()),
                    decision_policy: Some("task".to_string()),
                    decision_evidence: Some(evidence.to_string()),
                }),
                checkpoint: None,
                active_key: None,
                lease_owner: None,
                lease_epoch: 0,
                lease_expires_at: None,
                claims: 0,
                recoveries: 0,
                cancel_requested: false,
                error: None,
                requested_by: None,
                created_at: now,
                updated_at: now,
                claimed_at: None,
                finished_at: None,
            };
        let evidence = "{\"scope\":\"scope:⟨s⟩\",\"key\":\"k\",\"claims\":[]}";
        assert!(validate_conflict_task(&row(
            "memory_reflect",
            Some("conflict:scope:⟨s⟩:k"),
            None,
            evidence
        ))
        .is_ok());
        assert!(validate_conflict_task(&row(
            "memory_reflect",
            Some("conflict:scope:⟨s⟩:k"),
            Some("cluster"),
            evidence
        ))
        .is_err());
        assert!(validate_conflict_task(&row(
            "memory_reflect",
            Some("promotion:memory:⟨m⟩"),
            None,
            evidence
        ))
        .is_err());
        assert!(validate_conflict_task(&row(
            "memory_consolidate",
            Some("conflict:x"),
            None,
            evidence
        ))
        .is_err());
        assert!(validate_conflict_task(&row(
            "memory_reflect",
            Some("conflict:scope:⟨s⟩:k"),
            None,
            "{}"
        ))
        .is_err());
    }
}
