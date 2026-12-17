//! WQ-13 B1 - assigned repository identity.
//!
//! The boot resolver in [`crate::identity`] decides the *sighting key*
//! (explicit key / configured URL / origin remote / folder). This module turns
//! a sighting into the **assigned** `repo:<ulid>` once a store is available:
//!
//! - an exact `remote` match in `repo_remote` is the same repo (history);
//! - a legacy `repo.remote` match is adopted and its history is seeded;
//! - a valid `.ibis/identity.json` declaration is the same repo;
//! - otherwise a new `repo:<ulid>` is minted and, for a no-remote repo, the
//!   declaration is written into the repository.
//!
//! The resolver never guesses a continuation for an unknown remote: that is
//! the B5 judgement. It only performs the exact, decisive lookups above.
//!
//! The resolved map is cached on [`AppState`] (`repo_ids`) so every write lane
//! that already holds a display name or a sighting key resolves the same
//! assigned id without a DB round-trip.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ibis_ai::AIProvider;
use ibis_core::config::{Config, ContinuationResolve, ProjectConfig};
use ibis_db::executor::{Executor, QueryOutcome, Vars};
use ibis_db::ids::{format_record_id, is_safe_record_id, new_repo_id};
use ibis_db::value::{RecordId, Value};
use ibis_git::project::{
    normalize_remote_url, read_local_identity, read_origin_url, write_local_identity, LocalIdentity,
};
use ibis_search::rows;

use crate::identity::{
    collect_continuation_facts, decide_continuation_with, declaration_decision_key,
    deterministic_repo_id, resolve_identity_task, write_declaration_identity_memory,
    write_identity_memory, ContinuationDecision, ContinuationJudge, ContinuationOutcome,
    ContinuationSighting, GitOldRemoteProbe, NoProbe, OldRemoteProbe, ResolutionReport,
    IDENTITY_CONTINUED_EVENT, IDENTITY_FORKED_EVENT,
};
use crate::state::AppState;
use crate::tasks::TaskRunner;

/// Where the assigned id came from (diagnostics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoIdSource {
    /// An exact `repo_remote.remote` match (the append-only history).
    History,
    /// A legacy `repo.remote` match, adopted and seeded into the history.
    Legacy,
    /// A `.ibis/identity.json` (or `local://`) declaration.
    Local,
    /// A freshly minted `repo:<ulid>`.
    Assigned,
    /// WQ-13 B5: a forced fork (a live old remote is never a fusion).
    Fork,
    /// WQ-13 C5: the auto judgement resolved the sighting through a recorded
    /// resolution (same id).
    Judged,
}

impl RepoIdSource {
    pub fn as_str(self) -> &'static str {
        match self {
            RepoIdSource::History => "history",
            RepoIdSource::Legacy => "legacy",
            RepoIdSource::Local => "local",
            RepoIdSource::Assigned => "assigned",
            RepoIdSource::Fork => "fork",
            RepoIdSource::Judged => "judged",
        }
    }
}

/// One resolved repo identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoIdentity {
    /// Configured/discovered project name.
    pub project: String,
    /// Display label (mutable, never an id).
    pub label: String,
    /// The assigned id, `repo:<ulid>`.
    pub repo_id: String,
    /// The normalized current remote (`host/org/repo`), or empty.
    pub remote: String,
    pub source: RepoIdSource,
    pub warning: Option<String>,
}

/// A sighting before the store lookup.
#[derive(Debug, Clone)]
struct Sighting {
    project: String,
    label: String,
    folder: String,
    /// Normalized `host/org/repo`; empty when there is no usable remote.
    remote: String,
    /// A `local://<ulid>` declared in the config (D1).
    declared_local: Option<String>,
    /// The config sighting key (`ProjectConfig.key`), if any.
    declared_key: String,
    warning: Option<String>,
}

/// A sighting that could not be resolved because the continuation judgement
/// abstained. The task is the recorded abstention; the sighting stays
/// unresolved (no mint, no fusion) until `ibis identity resolve` applies it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingContinuation {
    pub project: String,
    pub label: String,
    pub remote: String,
    pub candidate: String,
    pub task_id: String,
}

/// The outcome of one sighting resolution.
enum ResolveOneOutcome {
    Resolved(RepoIdentity),
    Pending(PendingContinuation),
}

/// Resolves every configured project and discovered repo against the store,
/// then publishes the lookup map on the state.
///
/// A missing DB is a no-op (the boot can run clone-only). Failures are logged
/// per project and never abort the boot. An unmatched remote with continuation
/// evidence queues a `memory_reflect` task and stays unresolved; the next
/// sighting after the recorded resolution matches `remote_history`.
pub async fn resolve_repo_identities(state: &Arc<AppState>) -> Vec<RepoIdentity> {
    let Some(db) = state.db() else {
        return Vec::new();
    };
    let cfg = state.config();
    let tasks = state.tasks();
    let (resolved, map, pending) = resolve_repo_identities_with_continuation(
        db.as_ref(),
        &cfg,
        &state.active_repos,
        tasks.as_deref(),
        &GitOldRemoteProbe,
        state.search().ai.clone(),
    )
    .await;
    for continuation in &pending {
        tracing::warn!(
            target: "repo_identity",
            event = "identity_continuation_pending",
            project = %continuation.project,
            label = %continuation.label,
            remote = %continuation.remote,
            candidate = %continuation.candidate,
            task = %continuation.task_id,
            "identity_continuation_pending"
        );
    }
    // Extend, never replace: a late-bound workspace adds ids without losing
    // the already-resolved projects.
    let mut guard = state.repo_ids.write().unwrap();
    for (key, id) in map {
        match guard.get(&key) {
            Some(existing) if existing != &id => tracing::warn!(
                target: "repo_identity",
                key = %key,
                kept = %existing,
                ignored = %id,
                "repo_identity_key_collision"
            ),
            Some(_) => {}
            None => {
                guard.insert(key, id);
            }
        }
    }
    drop(guard);
    resolved
}

/// The store-only core, also used by the live tests without an [`AppState`].
///
/// **Test/legacy only; production must use [`resolve_repo_identities`]** (the
/// continuation-aware wrapper). Returns the resolved identities and the
/// lowercased lookup map; the caller publishes the map (the boot wrapper
/// extends [`AppState::repo_ids`]). This variant keeps the B1 behaviour for
/// callers without a task store/probe: an unmatched remote with no evidence
/// mints; with evidence it stays unresolved (no task can be queued).
pub async fn resolve_repo_identities_without_continuation(
    db: &dyn Executor,
    cfg: &Config,
    active_repos: &[String],
) -> (Vec<RepoIdentity>, HashMap<String, String>) {
    let (resolved, map, _) =
        resolve_repo_identities_with_continuation(db, cfg, active_repos, None, &NoProbe, None)
            .await;
    (resolved, map)
}

/// The continuation-aware core (B5 signature, unchanged). `tasks` is `Some` in
/// production (the E16 runner) and in the live acceptance; `probe` is a fake
/// there and the real `git ls-remote` probe in production. The C5 auto judge is
/// built from `embedder` when the policy is `auto`; tests that inject a labelled
/// fake use [`resolve_repo_identities_with_continuation_and_judge`].
pub async fn resolve_repo_identities_with_continuation(
    db: &dyn Executor,
    cfg: &Config,
    active_repos: &[String],
    tasks: Option<&TaskRunner>,
    probe: &dyn OldRemoteProbe,
    embedder: Option<Arc<dyn AIProvider>>,
) -> (
    Vec<RepoIdentity>,
    HashMap<String, String>,
    Vec<PendingContinuation>,
) {
    resolve_repo_identities_with_continuation_and_judge(
        db,
        cfg,
        active_repos,
        tasks,
        probe,
        embedder,
        None,
    )
    .await
}

/// As [`resolve_repo_identities_with_continuation`], with the C5 auto judge
/// override (`None` builds the production AI judge from `embedder`).
pub async fn resolve_repo_identities_with_continuation_and_judge(
    db: &dyn Executor,
    cfg: &Config,
    active_repos: &[String],
    tasks: Option<&TaskRunner>,
    probe: &dyn OldRemoteProbe,
    embedder: Option<Arc<dyn AIProvider>>,
    judge: Option<&ContinuationJudge>,
) -> (
    Vec<RepoIdentity>,
    HashMap<String, String>,
    Vec<PendingContinuation>,
) {
    let (resolve_policy, warnings) = cfg.identity.continuation.resolve_policy();
    for warning in warnings {
        tracing::warn!(target: "repo_identity", "{warning}");
    }
    let mut sightings: Vec<Sighting> = Vec::new();
    let mut seen_folders: HashSet<String> = HashSet::new();

    for project in &cfg.projects {
        let folder = project.working_repo_path.trim().to_string();
        let label = if project.name.trim().is_empty() {
            basename(&folder)
        } else {
            project.name.trim().to_string()
        };
        let (remote, warning) = remote_for(project);
        sightings.push(Sighting {
            project: project.name.trim().to_string(),
            label,
            folder: folder.clone(),
            remote,
            declared_local: local_from_key(&project.key),
            declared_key: project.key.trim().to_string(),
            warning,
        });
        if !folder.is_empty() {
            seen_folders.insert(folder.to_lowercase());
        }
    }

    // Discovered repos that are not in `projects[]` still need an assigned id
    // for the memory/ingest lanes. The label is the folder basename.
    for root in active_repos {
        let folder = root.trim().to_string();
        if folder.is_empty() || seen_folders.contains(&folder.to_lowercase()) {
            continue;
        }
        seen_folders.insert(folder.to_lowercase());
        let label = basename(&folder);
        let (remote, warning) = remote_for_folder(&folder);
        sightings.push(Sighting {
            project: label.clone(),
            label,
            folder,
            remote,
            declared_local: None,
            declared_key: String::new(),
            warning,
        });
    }

    let mut resolved: Vec<RepoIdentity> = Vec::with_capacity(sightings.len());
    let mut map: HashMap<String, String> = HashMap::new();
    let mut pending: Vec<PendingContinuation> = Vec::new();
    for sighting in &sightings {
        match resolve_one(
            db,
            sighting,
            tasks,
            probe,
            resolve_policy,
            embedder.clone(),
            judge,
        )
        .await
        {
            Ok(ResolveOneOutcome::Resolved(identity)) => {
                publish_keys(&mut map, sighting, &identity);
                tracing::info!(
                    target: "repo_identity",
                    project = %identity.project,
                    repo = %identity.repo_id,
                    label = %identity.label,
                    remote = %identity.remote,
                    source = identity.source.as_str(),
                    warning = identity.warning.as_deref().unwrap_or(""),
                    "repo_identity_resolved"
                );
                resolved.push(identity);
            }
            Ok(ResolveOneOutcome::Pending(continuation)) => {
                tracing::warn!(
                    target: "repo_identity",
                    event = "identity_continuation_pending",
                    project = %continuation.project,
                    label = %continuation.label,
                    remote = %continuation.remote,
                    candidate = %continuation.candidate,
                    task = %continuation.task_id,
                    "identity_continuation_pending"
                );
                pending.push(continuation);
            }
            Err(error) => {
                tracing::warn!(
                    target: "repo_identity",
                    project = %sighting.project,
                    label = %sighting.label,
                    "repo_identity_failed: {error}"
                );
            }
        }
    }

    (resolved, map, pending)
}

/// Resolves one sighting. The order is decisive and never guesses:
/// history → legacy current remote → local declaration → continuation
/// judgement → mint.
///
/// A matched sighting never reaches the judgement. An unmatched remote builds
/// the continuation brief: no evidence mints (the B1 new sighting), a live old
/// remote forces a fork, and a linked-but-unrecorded sighting queues the task
/// and stays unresolved (no mint, no fusion).
async fn resolve_one(
    db: &dyn Executor,
    sighting: &Sighting,
    tasks: Option<&TaskRunner>,
    probe: &dyn OldRemoteProbe,
    resolve_policy: ContinuationResolve,
    embedder: Option<Arc<dyn AIProvider>>,
    judge: Option<&ContinuationJudge>,
) -> Result<ResolveOneOutcome, String> {
    let local_file = read_local_identity(&sighting.folder);
    let local_ulid = local_file
        .as_ref()
        .and_then(|identity| identity.repo_ulid());
    let declared_ulid = sighting.declared_local.clone();
    let mut warning = sighting.warning.clone();
    let mut source = RepoIdSource::Assigned;
    let mut repo_id: Option<String> = None;
    let mut fork_parent: Option<String> = None;
    let mut fork_verdict: Option<ibis_decide::Verdict<crate::identity::ContinuationConclusion>> =
        None;

    if !sighting.remote.is_empty() {
        if let Some(id) = lookup_history(db, &sighting.remote).await? {
            repo_id = Some(id);
            source = RepoIdSource::History;
        } else if let Some(id) = lookup_current_remote(db, &sighting.remote).await? {
            repo_id = Some(id);
            source = RepoIdSource::Legacy;
        }
    }

    if repo_id.is_none() {
        if let Some(ulid) = local_ulid.clone().or(declared_ulid.clone()) {
            repo_id = Some(format_record_id("repo", &ulid));
            source = RepoIdSource::Local;
        }
    }

    if repo_id.is_none() && !sighting.remote.is_empty() {
        let continuation_sighting = ContinuationSighting {
            label: sighting.label.clone(),
            folder: sighting.folder.clone(),
            remote: sighting.remote.clone(),
            declaration: local_ulid
                .as_deref()
                .map(|ulid| format_record_id("repo", ulid)),
        };
        let facts = collect_continuation_facts(db, &continuation_sighting, probe).await?;
        match decide_continuation_with(tasks, facts, resolve_policy, judge, embedder.clone())
            .await?
        {
            ContinuationDecision::NewSighting => {
                source = RepoIdSource::Assigned;
                repo_id = Some(new_repo_id());
            }
            ContinuationDecision::Forked { parent, verdict } => {
                source = RepoIdSource::Fork;
                fork_parent = Some(parent.clone());
                fork_verdict = Some(verdict);
                repo_id = Some(deterministic_repo_id(&format!(
                    "{}:{}",
                    sighting.remote, parent
                )));
            }
            // WQ-13 C5: the auto judge resolved the sighting through the
            // recorded-resolution surface (the task was enqueued by the
            // decision). The apply reuses the same code the CLI runs.
            ContinuationDecision::Continued {
                candidate,
                task_id,
                verdict,
                previous_remote,
                judge,
            } => {
                let mut extra = serde_json::json!({
                    "previous_remote": previous_remote,
                    "undo": format!("ibis identity undo --decision {task_id} --reason <text>"),
                    "policy": "auto",
                });
                if let Some(record) = judge {
                    extra["judge"] = serde_json::to_value(record)
                        .map_err(|error| format!("auto judge evidence: {error}"))?;
                }
                let report = apply_auto_decision(
                    db,
                    tasks,
                    &task_id,
                    ContinuationOutcome::Continued,
                    &verdict.rationale,
                    &extra,
                    embedder.clone(),
                )
                .await?;
                let repo_id = report.repo.ok_or_else(|| {
                    format!(
                        "the auto continued resolution `{task_id}` recorded no repo for \
                         `{candidate}`"
                    )
                })?;
                return Ok(ResolveOneOutcome::Resolved(RepoIdentity {
                    project: sighting.project.clone(),
                    label: sighting.label.clone(),
                    repo_id,
                    remote: sighting.remote.clone(),
                    source: RepoIdSource::Judged,
                    warning: None,
                }));
            }
            ContinuationDecision::JudgedFork {
                parent,
                task_id,
                verdict,
                judge,
            } => {
                let mut extra = serde_json::json!({
                    "undo": "the fork edge is permanent (D5); a later scope can link the repos, \
                             never fuse them",
                    "policy": "auto",
                });
                if let Some(record) = judge {
                    extra["judge"] = serde_json::to_value(record)
                        .map_err(|error| format!("auto judge evidence: {error}"))?;
                }
                let report = apply_auto_decision(
                    db,
                    tasks,
                    &task_id,
                    ContinuationOutcome::Forked,
                    &verdict.rationale,
                    &extra,
                    embedder.clone(),
                )
                .await?;
                let repo_id = report.repo.ok_or_else(|| {
                    format!("the auto fork resolution `{task_id}` recorded no repo")
                })?;
                tracing::info!(
                    target: "repo_identity",
                    event = "identity_forked",
                    repo = %repo_id,
                    parent = %parent,
                    remote = %sighting.remote,
                    rationale = %verdict.rationale,
                    "identity_forked"
                );
                return Ok(ResolveOneOutcome::Resolved(RepoIdentity {
                    project: sighting.project.clone(),
                    label: sighting.label.clone(),
                    repo_id,
                    remote: sighting.remote.clone(),
                    source: RepoIdSource::Fork,
                    warning: Some(format!(
                        "the auto continuation judgement forked from {parent}; the new repo is \
                         linked by forked_from"
                    )),
                }));
            }
            ContinuationDecision::Pending { task_id, candidate } => {
                return Ok(ResolveOneOutcome::Pending(PendingContinuation {
                    project: sighting.project.clone(),
                    label: sighting.label.clone(),
                    remote: sighting.remote.clone(),
                    candidate,
                    task_id,
                }));
            }
            ContinuationDecision::RefusedContinued => {
                return Err(
                    "the continuation judgement proposed `continued`; B5 refuses to apply it \
                     without a recorded resolution (no mint, no fusion)"
                        .to_string(),
                );
            }
        }
    }

    let mut repo_id = repo_id.unwrap_or_else(|| {
        source = RepoIdSource::Assigned;
        new_repo_id()
    });

    if local_file.is_some()
        && !sighting.remote.is_empty()
        && local_ulid
            .as_deref()
            .map(|ulid| format_record_id("repo", ulid) != repo_id)
            .unwrap_or(false)
    {
        warning = Some(
            "the repo-local identity.json does not match the remote history; the remote wins"
                .to_string(),
        );
    }

    let mut existing = lookup_repo(db, &repo_id).await?;
    // WQ-13 B6.2 (`identity.continuation.resolve = declaration`): a matching
    // repo-local declaration may apply the continuation automatically, but the
    // hard law still wins: a live old remote is a fork, never a fusion.
    let mut declaration_continuation = false;
    let mut declaration_old_remote = String::new();
    if resolve_policy == ContinuationResolve::Declaration
        && source == RepoIdSource::Local
        && local_file.is_some()
        && local_ulid.is_some()
        && !sighting.remote.is_empty()
    {
        if let Some(row) = &existing {
            if row.remote != sighting.remote {
                let old_remote = row.remote.clone();
                let reachability = if old_remote.is_empty() {
                    crate::identity::OldRemoteReachability::Unknown
                } else {
                    probe.probe(&old_remote).await
                };
                if reachability == crate::identity::OldRemoteReachability::Live {
                    let parent = repo_id.clone();
                    source = RepoIdSource::Fork;
                    fork_parent = Some(parent.clone());
                    repo_id = deterministic_repo_id(&format!("{}:{}", sighting.remote, parent));
                    existing = lookup_repo(db, &repo_id).await?;
                } else if row.status == "active" {
                    // D7: an archived/deleted repo is not silently continued;
                    // the declaration still resolves the id and the lifecycle
                    // warning below applies.
                    declaration_continuation = true;
                    declaration_old_remote = old_remote;
                }
            }
        }
    }

    match &existing {
        Some(row) => {
            update_label(db, &repo_id, &sighting.label).await?;
            if !sighting.remote.is_empty() && row.remote != sighting.remote {
                update_current_remote(db, &repo_id, &sighting.remote).await?;
            }
            if row.status != "active" {
                warning = Some(format!(
                    "repo {} is {}; a continuation/lifecycle judgement is required before writes",
                    repo_id, row.status
                ));
            }
        }
        None => {
            create_repo(db, &repo_id, &sighting.label, &sighting.remote).await?;
        }
    }

    if !sighting.remote.is_empty() {
        upsert_remote_history(db, &repo_id, &sighting.remote).await?;
    } else if local_file.is_none() {
        // D1: a no-remote repo declares its assigned key in the repository.
        if let Some(ulid) = repo_ulid(&repo_id) {
            let identity = LocalIdentity::new(&ulid);
            if let Err(error) = write_local_identity(&sighting.folder, &identity) {
                warning = Some(format!(
                    "could not write {} ({}); add it manually: {}",
                    ibis_git::project::IDENTITY_FILE,
                    error,
                    serde_json::to_string(&identity).unwrap_or_default()
                ));
            }
        }
    }

    if let Some(parent) = &fork_parent {
        record_fork_edge(db, &repo_id, parent).await?;
        let key = repo_ulid(&repo_id).unwrap_or_else(|| repo_id.clone());
        let rationale = fork_verdict
            .as_ref()
            .map(|verdict| verdict.rationale.as_str())
            .unwrap_or("a live old remote is a fork, never a fusion");
        let memory = write_fork_memory(
            db,
            &repo_id,
            parent,
            &sighting.remote,
            &key,
            rationale,
            embedder.clone(),
        )
        .await;
        let memory = match memory {
            Ok(memory) => Ok(memory),
            Err(error) => {
                tracing::warn!(
                    target: "repo_identity",
                    repo = %repo_id,
                    parent = %parent,
                    "identity fork memory embedding failed; writing the lexical memory: {error}"
                );
                write_fork_memory(
                    db,
                    &repo_id,
                    parent,
                    &sighting.remote,
                    &key,
                    rationale,
                    None,
                )
                .await
            }
        };
        if let Err(error) = memory {
            tracing::warn!(
                target: "repo_identity",
                repo = %repo_id,
                parent = %parent,
                "identity fork memory failed (the fork edge exists): {error}"
            );
        }
        tracing::info!(
            target: "repo_identity",
            event = "identity_forked",
            repo = %repo_id,
            parent = %parent,
            remote = %sighting.remote,
            rationale = %rationale,
            "identity_forked"
        );
        warning = Some(format!(
            "a live old remote forced a fork from {parent}; the new repo is linked by forked_from"
        ));
    }

    if declaration_continuation {
        // WQ-13 B6.2: the declaration policy records the continuation as a
        // real event + recall-visible memory, best-effort on the embedding.
        let key = declaration_decision_key(&repo_id, &sighting.remote);
        let memory = write_declaration_identity_memory(
            db,
            &repo_id,
            &declaration_old_remote,
            &sighting.remote,
            &key,
            "repo_identity",
            embedder.clone(),
        )
        .await;
        let memory = match memory {
            Ok(memory) => Ok(memory),
            Err(error) => {
                tracing::warn!(
                    target: "repo_identity",
                    repo = %repo_id,
                    "identity continuation memory embedding failed; writing the lexical memory: {error}"
                );
                write_declaration_identity_memory(
                    db,
                    &repo_id,
                    &declaration_old_remote,
                    &sighting.remote,
                    &key,
                    "repo_identity",
                    None,
                )
                .await
            }
        };
        match memory {
            Ok(memory) => tracing::info!(
                target: "repo_identity",
                event = IDENTITY_CONTINUED_EVENT,
                repo = %repo_id,
                from_remote = %declaration_old_remote,
                remote = %sighting.remote,
                memory = %memory,
                "identity_continued"
            ),
            Err(error) => tracing::warn!(
                target: "repo_identity",
                repo = %repo_id,
                "identity continuation memory failed: {error}"
            ),
        }
    }

    Ok(ResolveOneOutcome::Resolved(RepoIdentity {
        project: sighting.project.clone(),
        label: sighting.label.clone(),
        repo_id,
        remote: sighting.remote.clone(),
        source,
        warning,
    }))
}

/// WQ-13 C5: applies an auto judgement through the recorded-resolution
/// surface. The decision task was enqueued by the judgement; this claims it,
/// applies the outcome, records the provider rationale/undo and finishes it.
/// The boot path is best-effort on the embedding (B6.2): the failed embed
/// happens before the claim, so the task is still queued and the lexical retry
/// is safe.
#[allow(clippy::too_many_arguments)]
async fn apply_auto_decision(
    db: &dyn Executor,
    tasks: Option<&TaskRunner>,
    task_id: &str,
    outcome: ContinuationOutcome,
    reason: &str,
    extra: &serde_json::Value,
    embedder: Option<Arc<dyn AIProvider>>,
) -> Result<ResolutionReport, String> {
    let store = tasks.map(|tasks| tasks.store()).ok_or_else(|| {
        "the auto continuation decision has no task store; the sighting stays unresolved"
            .to_string()
    })?;
    let first = resolve_identity_task(
        db,
        store.as_ref(),
        task_id,
        outcome,
        reason,
        "repo_identity_auto",
        embedder,
        Some(extra),
    )
    .await;
    match first {
        Ok(report) => Ok(report),
        Err(error) if error.contains("embedding") => {
            tracing::warn!(
                target: "repo_identity",
                task = %task_id,
                "auto identity memory embedding failed; retrying lexically: {error}"
            );
            resolve_identity_task(
                db,
                store.as_ref(),
                task_id,
                outcome,
                reason,
                "repo_identity_auto",
                None,
                Some(extra),
            )
            .await
        }
        Err(error) => Err(error),
    }
}

/// WQ-13 B6.2: the forced-fork memory, best-effort on the embedding. The
/// caller retries with `None` when the provider/embed fails; the permanent
/// `forked_from` edge is the durable lineage record either way.
#[allow(clippy::too_many_arguments)]
async fn write_fork_memory(
    db: &dyn Executor,
    repo_id: &str,
    parent: &str,
    remote: &str,
    key: &str,
    rationale: &str,
    embedder: Option<Arc<dyn AIProvider>>,
) -> Result<String, String> {
    write_identity_memory(
        db,
        repo_id,
        IDENTITY_FORKED_EVENT,
        key,
        &format!("identity_forked: `{parent}` -> `{repo_id}`"),
        &format!(
            "Repository identity forked: `{repo_id}` was forked from `{parent}` for the new \
             remote `{remote}`. The parent keeps its id, memories and remote_history; the fork edge \
             is permanent. {rationale}"
        ),
        serde_json::json!({
            "identity_event": IDENTITY_FORKED_EVENT,
            "repo": repo_id,
            "parent": parent,
            "to_remote": remote,
            "rationale": rationale,
            "undo": "the fork edge is permanent (D5); a later scope can link the repos, never fuse them",
        }),
        "repo_identity",
        embedder,
    )
    .await
}

/// WQ-13 B5: the permanent `child -forked_from-> parent` lineage edge.
pub async fn record_fork_edge(
    db: &dyn Executor,
    child_repo: &str,
    parent_repo: &str,
) -> Result<(), String> {
    ibis_search::memory::scope::record_fork(db, child_repo, parent_repo)
        .await
        .map(|_| ())
        .map_err(|error| format!("record forked_from: {error}"))
}

/// Publishes every lookup key a lane may hold: display name, label, config
/// key, folder basename, remote and the local declaration.
fn publish_keys(map: &mut HashMap<String, String>, sighting: &Sighting, identity: &RepoIdentity) {
    let mut keys = vec![
        identity.project.clone(),
        identity.label.clone(),
        sighting.declared_key.clone(),
        basename(&sighting.folder),
        identity.remote.clone(),
        identity.repo_id.clone(),
    ];
    if let Some(ulid) = repo_ulid(&identity.repo_id) {
        keys.push(format!("local://{ulid}"));
    }
    for key in keys {
        let key = key.trim().to_lowercase();
        if key.is_empty() {
            continue;
        }
        match map.get(&key) {
            Some(existing) if existing != &identity.repo_id => tracing::warn!(
                target: "repo_identity",
                key = %key,
                kept = %existing,
                ignored = %identity.repo_id,
                "repo_identity_key_collision"
            ),
            Some(_) => {}
            None => {
                map.insert(key, identity.repo_id.clone());
            }
        }
    }
}

fn remote_for(project: &ProjectConfig) -> (String, Option<String>) {
    let url = project.url.trim();
    let origin = if url.is_empty() {
        read_origin_url(&project.working_repo_path).unwrap_or_default()
    } else {
        String::new()
    };
    for (value, source) in [(url, "url"), (origin.as_str(), "remote")] {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if let Some(normalized) = normalize_remote_url(value) {
            return (normalized, None);
        }
        // A0-10 quirk: the first non-empty source wins even when invalid; a
        // bad configured URL masks a valid origin.
        return (
            String::new(),
            Some(format!(
                "project `{}`: {source} {value:?} is not a normalizable git remote; \
                 using the local declaration or a new assigned id",
                project.name
            )),
        );
    }
    (String::new(), None)
}

fn remote_for_folder(folder: &str) -> (String, Option<String>) {
    let origin = read_origin_url(folder).unwrap_or_default();
    let origin = origin.trim();
    if origin.is_empty() {
        return (String::new(), None);
    }
    match normalize_remote_url(origin) {
        Some(remote) => (remote, None),
        None => (
            String::new(),
            Some(format!(
                "repo `{folder}`: origin remote {origin:?} is not normalizable; \
                 using the local declaration or a new assigned id"
            )),
        ),
    }
}

fn local_from_key(key: &str) -> Option<String> {
    let ulid = key.trim().strip_prefix("local://")?;
    (ulid.len() == 26 && ulid::Ulid::from_string(ulid).is_ok()).then(|| ulid.to_string())
}

/// Normalizes a decoded record id to the canonical wrapped form
/// (`repo:⟨ulid⟩`), so a history lookup and a local declaration compare
/// equal. `format_record_id` is idempotent on an already-wrapped key.
fn canonical_repo_id(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    format_record_id("repo", raw)
}

fn repo_ulid(repo_id: &str) -> Option<String> {
    let key = repo_id.trim().strip_prefix("repo:")?;
    let key = key
        .strip_prefix('⟨')
        .and_then(|key| key.strip_suffix('⟩'))
        .unwrap_or(key);
    (key.len() == 26 && ulid::Ulid::from_string(key).is_ok()).then(|| key.to_string())
}

fn basename(folder: &str) -> String {
    let folder = folder.trim().trim_end_matches(['/', '\\']);
    std::path::Path::new(folder)
        .file_name()
        .map(|name| name.to_string_lossy().trim().to_string())
        .unwrap_or_default()
}

pub(crate) struct RepoRow {
    pub(crate) remote: String,
    pub(crate) status: String,
}

async fn lookup_history(db: &dyn Executor, remote: &str) -> Result<Option<String>, String> {
    let mut vars = Vars::new();
    vars.insert("remote".into(), Value::from_t(remote));
    let outcome = db
        .smart_query(
            "SELECT repo FROM repo_remote WHERE remote = $remote LIMIT 1;",
            vars,
        )
        .await
        .map_err(|error| format!("repo_remote lookup: {error}"))?;
    Ok(first_row(&outcome)
        .map(|row| canonical_repo_id(&rows::record_id(rows::field(&row, "repo")))))
}

async fn lookup_current_remote(db: &dyn Executor, remote: &str) -> Result<Option<String>, String> {
    let mut vars = Vars::new();
    vars.insert("remote".into(), Value::from_t(remote));
    let outcome = db
        .smart_query("SELECT id FROM repo WHERE remote = $remote LIMIT 1;", vars)
        .await
        .map_err(|error| format!("repo remote lookup: {error}"))?;
    Ok(first_row(&outcome).map(|row| canonical_repo_id(&rows::record_id(rows::field(&row, "id")))))
}

pub(crate) async fn lookup_repo(
    db: &dyn Executor,
    repo_id: &str,
) -> Result<Option<RepoRow>, String> {
    if !is_safe_record_id(repo_id) {
        return Err(format!("invalid repo id {repo_id:?}"));
    }
    let outcome = db
        .smart_query(
            &format!("SELECT id, remote, status FROM {repo_id} LIMIT 1;"),
            Vars::new(),
        )
        .await
        .map_err(|error| format!("repo lookup: {error}"))?;
    let Some(row) = first_row(&outcome) else {
        return Ok(None);
    };
    let status = rows::scalar_string(rows::field(&row, "status"));
    Ok(Some(RepoRow {
        remote: rows::scalar_string(rows::field(&row, "remote")),
        status: if status.trim().is_empty() {
            "active".to_string()
        } else {
            status
        },
    }))
}

pub(crate) async fn create_repo(
    db: &dyn Executor,
    repo_id: &str,
    label: &str,
    remote: &str,
) -> Result<(), String> {
    if !is_safe_record_id(repo_id) {
        return Err(format!("invalid repo id {repo_id:?}"));
    }
    let mut vars = Vars::new();
    vars.insert("label".into(), Value::from_t(label));
    vars.insert(
        "remote".into(),
        if remote.is_empty() {
            Value::None
        } else {
            Value::from_t(remote)
        },
    );
    db.smart_query(
        &format!(
            "CREATE {repo_id} SET label = $label, remote = $remote, \
             status = 'active', created_at = time::now();"
        ),
        vars,
    )
    .await
    .map_err(|error| format!("create repo: {error}"))?;
    // WQ-13 B3: a repo owns its automatic home scope from the moment it is
    // created. The ensure is idempotent and a failure never blocks the repo
    // (the boot reconciliation repairs it; the memory write path re-ensures).
    if let Err(error) = ibis_search::memory::scope::ensure_home_scope(db, repo_id).await {
        tracing::warn!(
            target: "repo_identity",
            repo = %repo_id,
            "home_scope_create_failed: {error}"
        );
    }
    Ok(())
}

pub(crate) async fn update_label(
    db: &dyn Executor,
    repo_id: &str,
    label: &str,
) -> Result<(), String> {
    if !is_safe_record_id(repo_id) {
        return Err(format!("invalid repo id {repo_id:?}"));
    }
    let mut vars = Vars::new();
    vars.insert("label".into(), Value::from_t(label));
    db.smart_query(&format!("UPDATE {repo_id} SET label = $label;"), vars)
        .await
        .map_err(|error| format!("update repo label: {error}"))?;
    Ok(())
}

pub(crate) async fn update_current_remote(
    db: &dyn Executor,
    repo_id: &str,
    remote: &str,
) -> Result<(), String> {
    if !is_safe_record_id(repo_id) {
        return Err(format!("invalid repo id {repo_id:?}"));
    }
    let mut vars = Vars::new();
    vars.insert("remote".into(), Value::from_t(remote));
    db.smart_query(&format!("UPDATE {repo_id} SET remote = $remote;"), vars)
        .await
        .map_err(|error| format!("update repo remote: {error}"))?;
    Ok(())
}

/// Appends/refreshes the `(repo, remote)` history row and makes it the only
/// active one. The UNIQUE `remote` index is the cross-repo barrier.
pub(crate) async fn upsert_remote_history(
    db: &dyn Executor,
    repo_id: &str,
    remote: &str,
) -> Result<(), String> {
    if !is_safe_record_id(repo_id) {
        return Err(format!("invalid repo id {repo_id:?}"));
    }
    let Some(ulid) = repo_ulid(repo_id) else {
        return Err(format!("repo id is not an assigned ULID: {repo_id:?}"));
    };
    let repo_record = RecordId::new("repo", ulid);
    let mut vars = Vars::new();
    vars.insert("repo".into(), Value::RecordId(repo_record.clone()));
    vars.insert("remote".into(), Value::from_t(remote));
    let outcome = db
        .smart_query(
            "SELECT id, active FROM repo_remote WHERE repo = $repo AND remote = $remote LIMIT 1;",
            vars,
        )
        .await
        .map_err(|error| format!("repo_remote row lookup: {error}"))?;
    let row = first_row(&outcome);
    let row_id = row
        .as_ref()
        .map(|row| rows::record_id(rows::field(row, "id")));
    let was_active = row
        .as_ref()
        .map(|row| matches!(rows::field(row, "active"), Value::Bool(true)))
        .unwrap_or(false);
    let existed = row.is_some();

    let mut deactivate = Vars::new();
    deactivate.insert("repo".into(), Value::RecordId(repo_record.clone()));
    deactivate.insert("remote".into(), Value::from_t(remote));
    db.smart_query(
        "UPDATE repo_remote SET active = false \
         WHERE repo = $repo AND active = true AND remote != $remote;",
        deactivate,
    )
    .await
    .map_err(|error| format!("repo_remote deactivate: {error}"))?;

    match row_id {
        Some(row_id) if is_safe_record_id(&row_id) => {
            let mut vars = Vars::new();
            vars.insert("active".into(), Value::Bool(true));
            db.smart_query(
                &format!("UPDATE {row_id} SET last_seen = time::now(), active = $active;"),
                vars,
            )
            .await
            .map_err(|error| format!("repo_remote refresh: {error}"))?;
        }
        _ => {
            let mut vars = Vars::new();
            vars.insert("repo".into(), Value::RecordId(repo_record.clone()));
            vars.insert("remote".into(), Value::from_t(remote));
            db.smart_query(
                "CREATE repo_remote SET repo = $repo, remote = $remote, \
                 first_seen = time::now(), last_seen = time::now(), active = true;",
                vars,
            )
            .await
            .map_err(|error| format!("repo_remote append: {error}"))?;
        }
    }
    if existed && !was_active {
        // The row existed but was history-only: it is active again now.
        tracing::debug!(
            target: "repo_identity",
            repo = %repo_id,
            remote = %remote,
            "repo_remote_reactivated"
        );
    }
    Ok(())
}

fn first_row(outcome: &QueryOutcome) -> Option<ibis_db::value::Object> {
    let rows = rows::normalize_rows(outcome)?;
    rows::object_rows(&rows).first().map(|row| (*row).clone())
}
