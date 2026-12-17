//! WQ-13 B5/B6.2: the store-backed identity recorder (the `memory_reflect`
//! abstention) and the recall-visible continuation memory.
//!
//! The recorder is synchronous by contract; it only buffers the `NewTask`s the
//! engine abstains on and the async resolver flushes them with
//! `TaskRunner::enqueue` after `decide` returns (no `block_on`, no lost task).
//! `write_identity_memory` is idempotent (deterministic memory id) and takes an
//! optional embedder: the CLI is strict (the vector is computed before the
//! task is claimed), the boot/forced-fork path is best-effort.

use std::sync::Arc;

use serde_json::{json, Value as JsonValue};
use sha2::{Digest, Sha256};

use ibis_ai::AIProvider;
use ibis_db::executor::{Executor, Vars};
use ibis_db::ids::{format_record_id, is_safe_record_id};
use ibis_db::value::{RecordId, Value};
use ibis_decide::{AppliedInvariant, Brief, EvidenceValue, Recorder, Task, Tension, Verdict};

use crate::tasks::NewTask;

use super::continuation::{repo_ulid, ContinuationConclusion, ContinuationFacts};
use super::project::confidence_name;
use super::resolve::{IDENTITY_CONTINUED_EVENT, IDENTITY_FORKED_EVENT};
/// The recorder buffers the `memory_reflect` task(s) the engine abstains on.
/// It is synchronous by contract; the async caller flushes the buffer with
/// `TaskRunner::enqueue` after `decide` returns (no `block_on`, no lost task).
pub struct ContinuationRecorder {
    facts: ContinuationFacts,
    actor: String,
    pending: Vec<NewTask>,
    errors: Vec<String>,
    verdicts: Vec<Verdict<ContinuationConclusion>>,
}

impl ContinuationRecorder {
    pub fn new(facts: ContinuationFacts, actor: &str) -> Self {
        Self {
            facts,
            actor: actor.to_string(),
            pending: Vec::new(),
            errors: Vec::new(),
            verdicts: Vec::new(),
        }
    }

    pub fn pending(&self) -> &[NewTask] {
        &self.pending
    }

    pub fn errors(&self) -> &[String] {
        &self.errors
    }

    pub fn verdicts(&self) -> &[Verdict<ContinuationConclusion>] {
        &self.verdicts
    }

    pub(crate) fn take_pending(&mut self) -> Vec<NewTask> {
        std::mem::take(&mut self.pending)
    }
}

impl Recorder<ContinuationConclusion> for ContinuationRecorder {
    fn record_verdict(&mut self, verdict: &Verdict<ContinuationConclusion>) {
        let forced_by = verdict
            .invariants_applied
            .iter()
            .find(|invariant| invariant.forced)
            .map(|invariant| invariant.id)
            .unwrap_or("none");
        tracing::info!(
            target: "repo_identity",
            event = "identity_decision",
            subject = %verdict.subject,
            conclusion = verdict.conclusion.as_str(),
            candidate = verdict.conclusion.candidate().unwrap_or(""),
            confidence = confidence_name(verdict.confidence),
            forced_by,
            rationale = %verdict.rationale,
            reversible_by = ?verdict.reversible_by,
            "identity_decision"
        );
        self.verdicts.push(verdict.clone());
    }

    fn record_task(&mut self, task: &Task) {
        let project = self
            .facts
            .primary_candidate()
            .map(|candidate| candidate.repo_id.clone())
            .unwrap_or_else(|| self.facts.label.clone());
        let evidence = task_evidence_json(task, &self.facts);
        match NewTask::identity_reflection(
            &project,
            &task.subject,
            &task.reason,
            task.policy.as_str(),
            &evidence,
            &self.actor,
        ) {
            Ok(new_task) => self.pending.push(new_task),
            Err(error) => {
                let message = format!("invalid identity task envelope: {error}");
                tracing::error!(target: "repo_identity", "{message}");
                self.errors.push(message);
            }
        }
    }
}

fn task_evidence_json(task: &Task, facts: &ContinuationFacts) -> String {
    decision_evidence_json(
        &task.brief,
        &task.invariants_applied,
        &task.reason,
        task.policy.as_str(),
        facts,
    )
}

/// The shared identity decision evidence: the brief facts, the tension, the
/// invariants and the candidate/remote/label/folder/declaration/candidates.
/// B5's task recorder and C5's auto verdict recorder both use it, so the
/// envelope shape stays identical (`policy` is the only difference).
pub(crate) fn decision_evidence_json(
    brief: &Brief,
    invariants_applied: &[AppliedInvariant],
    reason: &str,
    policy: &str,
    facts: &ContinuationFacts,
) -> String {
    let evidence: Vec<JsonValue> = brief
        .evidence
        .iter()
        .map(|evidence| match &evidence.payload {
            EvidenceValue::Fact(value) => json!({
                "kind": evidence.kind,
                "source": evidence.source,
                "observed_at": evidence.observed_at,
                "fact": value,
            }),
            EvidenceValue::Score { value, method } => json!({
                "kind": evidence.kind,
                "source": evidence.source,
                "observed_at": evidence.observed_at,
                "score": value,
                "method": method,
            }),
        })
        .collect();
    let invariants: Vec<JsonValue> = invariants_applied
        .iter()
        .map(|invariant| {
            json!({
                "id": invariant.id,
                "severity": format!("{:?}", invariant.severity),
                "rationale": invariant.rationale,
                "detail": invariant.detail,
                "forced": invariant.forced,
            })
        })
        .collect();
    let tension = match &brief.tension {
        Tension::Quiet => "quiet",
        Tension::Tense { .. } => "tense",
    };
    json!({
        "subject": brief.subject,
        "brief_reason": reason,
        "policy": policy,
        "tension": tension,
        "tension_reason": brief.tension_reason(),
        "evidence": evidence,
        "invariants": invariants,
        "candidate": facts.primary_candidate().map(|candidate| candidate.repo_id.clone()),
        "remote": facts.remote,
        "label": facts.label,
        "folder": facts.folder,
        "declaration": facts.declaration,
        "candidates": facts.candidates,
    })
    .to_string()
}

/// The exact record of one identity memory. The strict CLI path builds it
/// before claiming the task, so the embedding is computed against the text
/// that will be written; the best-effort paths build it at the write site.
#[derive(Debug, Clone)]
pub(crate) struct IdentityMemorySpec {
    pub event: &'static str,
    pub repo: String,
    pub title: String,
    pub content: String,
    pub details: JsonValue,
}

/// A spec plus the vector computed for its exact title/content.
#[derive(Debug, Clone)]
pub(crate) struct PreparedIdentityMemory {
    pub spec: IdentityMemorySpec,
    pub embedding: Vec<f64>,
}

/// The memory a recorded `continued` resolution writes.
pub(crate) fn continued_memory_spec(
    candidate: &str,
    remote: &str,
    reason: &str,
    task_id: &str,
) -> IdentityMemorySpec {
    IdentityMemorySpec {
        event: IDENTITY_CONTINUED_EVENT,
        repo: candidate.to_string(),
        title: format!("identity_continued: `{remote}` -> `{candidate}`"),
        content: format!(
            "Repository identity continued: the remote moved to `{remote}` and the repo id \
             `{candidate}` is unchanged. Reason: {reason}. The old remote stays in \
             remote_history; no memory moved. Undo: edit the current remote/history."
        ),
        details: json!({
            "identity_event": IDENTITY_CONTINUED_EVENT,
            "repo": candidate,
            "to_remote": remote,
            "reason": reason,
            "task": task_id,
            "candidate": candidate,
            "undo": "edit the current remote/history; the repo id and the memories never moved",
        }),
    }
}

/// The memory a recorded `forked` resolution writes.
pub(crate) fn forked_memory_spec(
    candidate: &str,
    new_repo: &str,
    remote: &str,
    reason: &str,
    task_id: &str,
) -> IdentityMemorySpec {
    IdentityMemorySpec {
        event: IDENTITY_FORKED_EVENT,
        repo: new_repo.to_string(),
        title: format!("identity_forked: `{candidate}` -> `{new_repo}`"),
        content: format!(
            "Repository identity forked: `{new_repo}` was forked from `{candidate}` for the new \
             remote `{remote}`. The parent keeps its id, memories and remote_history; the fork \
             edge is permanent. Reason: {reason}."
        ),
        details: json!({
            "identity_event": IDENTITY_FORKED_EVENT,
            "repo": new_repo,
            "parent": candidate,
            "to_remote": remote,
            "reason": reason,
            "task": task_id,
            "undo": "the fork edge is permanent (D5); a later scope can link the repos, never fuse them",
        }),
    }
}

/// The memory the `declaration` policy writes when a matching
/// `.ibis/identity.json` applies the continuation (no task, no CLI).
pub(crate) fn declaration_memory_spec(
    repo_id: &str,
    old_remote: &str,
    remote: &str,
    key: &str,
) -> IdentityMemorySpec {
    IdentityMemorySpec {
        event: IDENTITY_CONTINUED_EVENT,
        repo: repo_id.to_string(),
        title: format!("identity_continued: `{remote}` -> `{repo_id}`"),
        content: format!(
            "Repository identity continued: the repo-local `.ibis/identity.json` declares \
             `{repo_id}` and the remote moved from `{old_remote}` to `{remote}`. The repo id is \
             unchanged; the old remote stays in remote_history; no memory moved. Reason: the \
             identity declaration matched (identity.continuation.resolve = declaration). Undo: \
             edit the current remote/history or the declaration."
        ),
        details: json!({
            "identity_event": IDENTITY_CONTINUED_EVENT,
            "repo": repo_id,
            "from_remote": old_remote,
            "to_remote": remote,
            "declaration": ".ibis/identity.json",
            "policy": "declaration",
            "decision_key": key,
            "undo": "edit the current remote/history or the declaration; the repo id and the memories never moved",
        }),
    }
}

/// Embeds the exact memory text (`title + content`) through the configured
/// provider. The vector is stored on `memory.embedding`; an error is returned
/// so the strict CLI can refuse to write a partial memory.
pub(crate) async fn embed_identity_text(
    provider: &dyn AIProvider,
    title: &str,
    content: &str,
) -> Result<Vec<f64>, String> {
    let text = format!("{title}\n\n{content}");
    let vector = provider
        .embed_text(&text)
        .await
        .map_err(|error| format!("identity memory embedding failed: {error}"))?;
    Ok(vector.into_iter().map(f64::from).collect())
}

/// Writes the recall-visible identity memory, idempotently (a deterministic
/// id from the event + decision key). `embedder` is optional: when present the
/// title + content are embedded and `memory.embedding` is written; when absent
/// the memory is lexical-only (the `--no-embedding` operator choice). An
/// embedding failure is returned before any write.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_identity_memory(
    db: &dyn Executor,
    repo_id: &str,
    event: &str,
    key: &str,
    title: &str,
    content: &str,
    details: JsonValue,
    actor: &str,
    embedder: Option<Arc<dyn AIProvider>>,
) -> Result<String, String> {
    let embedding = match embedder.as_deref() {
        Some(provider) => embed_identity_text(provider, title, content).await?,
        None => Vec::new(),
    };
    write_identity_memory_with_embedding(
        db, repo_id, event, key, title, content, details, actor, &embedding,
    )
    .await
}

/// Writes a prepared memory with the vector already computed for its exact
/// title/content (the strict CLI path, no second embed call).
pub(crate) async fn write_prepared_identity_memory(
    db: &dyn Executor,
    spec: &IdentityMemorySpec,
    key: &str,
    actor: &str,
    embedding: &[f64],
) -> Result<String, String> {
    write_identity_memory_with_embedding(
        db,
        &spec.repo,
        spec.event,
        key,
        &spec.title,
        &spec.content,
        spec.details.clone(),
        actor,
        embedding,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn write_identity_memory_with_embedding(
    db: &dyn Executor,
    repo_id: &str,
    event: &str,
    key: &str,
    title: &str,
    content: &str,
    details: JsonValue,
    actor: &str,
    embedding: &[f64],
) -> Result<String, String> {
    let Some(ulid) = repo_ulid(repo_id) else {
        return Err(format!("invalid repo id {repo_id:?}"));
    };
    if key.trim().is_empty() {
        return Err("identity memory needs a decision key".to_string());
    }
    let memory_id = format_record_id("memory", &format!("{event}_{key}"));
    if !is_safe_record_id(&memory_id) {
        return Err(format!("invalid memory id {memory_id:?}"));
    }
    let repo_record = RecordId::new("repo", ulid);
    let mut vars = Vars::new();
    vars.insert("title".into(), Value::from_t(title));
    vars.insert("content".into(), Value::from_t(content));
    vars.insert("owner".into(), Value::from_t(actor));
    vars.insert(
        "tags".into(),
        Value::from_t(vec!["identity".to_string(), event.to_string()]),
    );
    vars.insert(
        "details".into(),
        ibis_search::memory::details::json_to_surreal_value(&details).unwrap_or(Value::None),
    );
    vars.insert("repo".into(), Value::RecordId(repo_record));
    let embedding_sql = if embedding.is_empty() {
        String::new()
    } else {
        vars.insert("embedding".into(), Value::from_t(embedding.to_vec()));
        ", embedding = $embedding".to_string()
    };
    db.smart_query(
        &format!(
            "UPSERT {memory_id} SET kind = 'decision', title = $title, content = $content, \
             status = 'current', confidence = 1.0, visibility = 'team', owner = $owner, \
             tags = $tags, details = $details, project = $repo, created_at = time::now(), \
             updated_at = time::now(), memory_tier = 'medium', residual_surprise = 1.0, \
             momentum_acc = 0.0, relevance_weight = 1.0, decay_rate = 0.02, access_count = 0, \
             pinned = false{embedding_sql};"
        ),
        vars,
    )
    .await
    .map_err(|error| format!("write identity memory: {error}"))?;
    // WQ-13 B6.1: ownership is the scalar `project` set above; the legacy
    // `has_memory` edge is gone.
    Ok(memory_id)
}
/// The deterministic decision key of an automatic declaration continuation:
/// the repo ULID plus a digest of the new remote, so a retry cannot write a
/// second memory.
pub(crate) fn declaration_decision_key(repo_id: &str, remote: &str) -> String {
    let repo = repo_ulid(repo_id).unwrap_or_else(|| repo_id.to_string());
    let digest = Sha256::digest(remote.as_bytes());
    let suffix: String = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{repo}_{suffix}")
}

/// Writes the automatic declaration continuation memory (`identity_continued`)
/// with the exact text the strict CLI would use.
pub(crate) async fn write_declaration_identity_memory(
    db: &dyn Executor,
    repo_id: &str,
    old_remote: &str,
    remote: &str,
    key: &str,
    actor: &str,
    embedder: Option<Arc<dyn AIProvider>>,
) -> Result<String, String> {
    let spec = declaration_memory_spec(repo_id, old_remote, remote, key);
    write_identity_memory(
        db,
        &spec.repo,
        spec.event,
        key,
        &spec.title,
        &spec.content,
        spec.details,
        actor,
        embedder,
    )
    .await
}
