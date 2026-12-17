//! Memory / knowledge-graph / temporal tool handlers — the
//! AddTool closures for the 27 memory tools plus the 3 code-search
//! tools (`ask_project`, `analyze_blast_radius`, `find_dead_code`).

use std::sync::Arc;

use serde_json::{json, Value};

use crate::args::bool_arg;
#[allow(unused_imports)]
use crate::args::get_string_arg;
use crate::state::AppState;
use crate::tasks::{NewTask, TaskBegin, TaskRunOutcome};
use crate::tools::{error_result, json_result, text_result, with_ui_meta, ToolResult};

use ibis_db::ids::record_id_to_plain;

use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::capture::{
    build_session_digest, CaptureObservationParams, SessionCaptureParams,
};
use ibis_search::memory::export::MemoryExportParams;
use ibis_search::memory::harness::{read_harness_transcript, Harness};
use ibis_search::memory::insights::MemoryInsightsParams;
use ibis_search::memory::{
    MemoryListParams, MemoryPromoteParams, MemorySearchParams, MemoryUpdateParams, ReviewAction,
};
use ibis_search::ActorContext;

/// WQ-9 T4.2: comma-separated `tier` argument (`fast,medium,slow`); an empty
/// value yields no filter.
fn tiers_arg(args: &serde_json::Map<String, Value>) -> Vec<String> {
    get_string_arg(args, "tier")
        .split(',')
        .map(|tier| tier.trim().to_string())
        .filter(|tier| !tier.is_empty())
        .collect()
}

/// Memory-tool dispatch (called from [`crate::tools::dispatch`] for the
/// names below).
pub async fn dispatch(
    name: &str,
    args: serde_json::Map<String, Value>,
    state: &Arc<AppState>,
    actor: &ActorContext,
) -> ToolResult {
    match name {
        "provide_collaborative_memory" => provide_collaborative_memory(state, &args, actor).await,
        "save_reasoning_outcome" => save_reasoning_outcome(state, &args, actor).await,
        "memory_add" => memory_add(state, &args, actor).await,
        "memory_bootstrap_git_store" => memory_bootstrap_git_store(state, &args, actor).await,
        "memory_rebuild_git_notes" => memory_rebuild_git_notes(state, &args).await,
        "as_of_project" => as_of_project(state, &args).await,
        "memory_search" => memory_search(state, &args, actor).await,
        "memory_list" => memory_list(state, &args, actor).await,
        "memory_review" => memory_review(state, &args, actor).await,
        "memory_promote" => memory_promote(state, &args, actor).await,
        "memory_workstream_list" | "memory_workstreams" => memory_workstreams(state, actor).await,
        "memory_expand" => memory_expand(state, &args, actor).await,
        "memory_update" => memory_update(state, &args, actor).await,
        "memory_delete" => memory_delete(state, &args, actor).await,
        "memory_history" => memory_history(state, &args, actor).await,
        "store_rule" => store_rule(state, &args, actor).await,
        "get_rules" => get_rules(state, &args).await,
        "set_working_state" => set_working_state(state, &args, actor).await,
        "get_working_state" => get_working_state(state, &args, actor).await,
        "recent_failures" => recent_failures(state, &args).await,
        "why_changed" => why_changed(state, &args).await,
        "load_session_context" => load_session_context(state, &args, actor).await,
        "capture_observation" => capture_observation(state, &args, actor).await,
        "capture_session_delta" => capture_session_delta(state, &args, actor).await,
        "memory_consolidate" => memory_consolidate(state, &args, actor).await,
        "memory_share" => memory_share(state, &args, actor).await,
        "memory_export" => memory_export(state, &args, actor).await,
        "memory_import" => memory_import(state, &args, actor).await,
        "ingest_design_note" => ingest_design_note(state, &args, actor).await,
        "memory_insights" => memory_insights(state, &args, actor).await,
        "knowledge_diff" => knowledge_diff(state, &args).await,
        "ask_project" => ask_project(state, &args, actor).await,
        "analyze_blast_radius" => analyze_blast_radius(state, &args).await,
        "find_dead_code" => find_dead_code(state, &args).await,
        _ => error_result(format!("Unknown tool: {name}")),
    }
}

/// resolution folded into AppState.
fn resolve_project(state: &Arc<AppState>, explicit: &str) -> Result<String, ToolResult> {
    match state.resolve_memory_write_project(explicit) {
        Ok(name) => Ok(name),
        Err(e) => Err(error_result(e)),
    }
}

/// Repo root carried by the CLI-injected snapshot (`ibis_repo_state` for an
/// OpenCode export, a canonical `{"type":"repo"}` JSONL record otherwise).
fn transcript_workspace_root(transcript: &str) -> Option<String> {
    let state = ibis_search::memory::harness::extract_injected_repo_state(transcript)?;
    state
        .get("root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|root| !root.is_empty())
        .map(str::to_string)
}

/// WQ-13 B2: the commit/branch the server last saw for this repo.
///
/// `init_project` / `update_project_status` / `sync_local_patch` keep a
/// `RepoSession` keyed by the display name; a caller that passes the assigned
/// `repo:<ulid>` falls back to the name→id map. Empty values are honest: the
/// capture then carries no commit and the session `start_commit` stays unset.
fn repo_session_commit_branch(
    state: &Arc<AppState>,
    project_arg: &str,
    project_id: &str,
) -> (String, String) {
    let sessions = state.sessions.lock().unwrap();
    let direct = sessions
        .get(project_arg.trim())
        .or_else(|| sessions.get(project_id.trim()));
    let session = direct.or_else(|| {
        sessions
            .iter()
            .find_map(|(name, session)| (state.project_key(name) == project_id).then_some(session))
    });
    match session {
        Some(session) => (
            session.commit.trim().to_string(),
            session.branch.trim().to_string(),
        ),
        None => (String::new(), String::new()),
    }
}

/// C7: parses an optional JSON-object argument (`details`); empty = absent.
fn parse_json_object_arg(
    args: &serde_json::Map<String, Value>,
    name: &str,
) -> Result<Option<serde_json::Value>, ToolResult> {
    let raw = get_string_arg(args, name);
    if raw.trim().is_empty() {
        return Ok(None);
    }
    match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(value @ serde_json::Value::Object(_)) => Ok(Some(value)),
        Ok(_) => Err(error_result(format!(
            "invalid {name} JSON: expected an object"
        ))),
        Err(err) => Err(error_result(format!("invalid {name} JSON: {err}"))),
    }
}

/// F0.4 — resolves a memory's kind/title for the live-update resource URI
/// (single indexed lookup; degraded mode without a DB resolves to `None`).
async fn memory_identity(state: &Arc<AppState>, id: &str) -> Option<(String, String)> {
    match state
        .search()
        .expand_memory(&ibis_search::ActorContext::LOCAL, &[id.to_string()], "")
        .await
    {
        Ok(mut rows) => rows.pop().map(|m| (m.kind, m.title)),
        Err(e) => {
            tracing::debug!("resources/updated resolve skipped for {id}: {e}");
            None
        }
    }
}

/// F0.4 — fires `notifications/resources/updated` for one mutated memory:
/// the exact `ibis://memory/{kind}/{id}` URI, plus the
/// `ibis://rules/{name}` twin for rules.
async fn fire_memory_changed(state: &Arc<AppState>, id: &str, kind: &str, title: &str) {
    if kind.is_empty() {
        return;
    }
    state
        .resource_subs
        .fire(&crate::resources::memory_uri(kind, id))
        .await;
    if kind == "rule" && !title.trim().is_empty() {
        state
            .resource_subs
            .fire(&crate::resources::rule_uri(title))
            .await;
    }
}

/// F0.4 — resolves-then-fires for mutations that carry the memory id but
/// not its kind/title (update/delete/share). Best-effort: never fails the
/// tool result.
async fn notify_memory_changed(state: &Arc<AppState>, id: &str) {
    if let Some((kind, title)) = memory_identity(state, id).await {
        fire_memory_changed(state, id, &kind, &title).await;
    }
}

/// Scenario: provide_collaborative_memory
async fn provide_collaborative_memory(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let project_name = match resolve_project(state, &get_string_arg(args, "project_name")) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let memory_text = get_string_arg(args, "memory_text");
    let mut embedding: Vec<f64> = Vec::new();
    if let Some(emb) = args.get("embedding").and_then(Value::as_str) {
        if !emb.is_empty() {
            match serde_json::from_str::<Vec<f64>>(emb) {
                Ok(v) => embedding = v,
                Err(err) => return error_result(format!("invalid embedding JSON: {err}")),
            }
        }
    }
    let service = state.search();
    match service
        .add_collaborative_memory(actor, &project_name, &memory_text, embedding)
        .await
    {
        Ok(()) => {
            text_result("Collaborative memory successfully integrated into the knowledge graph.")
        }
        Err(e) => error_result(format!("Failed to add memory: {e}")),
    }
}

/// Scenario: save_reasoning_outcome
async fn save_reasoning_outcome(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let project_name = match resolve_project(state, &get_string_arg(args, "project_name")) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let question = get_string_arg(args, "question");
    let outcome_text = get_string_arg(args, "outcome_text");
    let mut sources = Vec::new();
    if let Some(src) = args.get("useful_sources").and_then(Value::as_str) {
        if !src.is_empty() {
            for p in src.split(',') {
                let p = p.trim();
                if !p.is_empty() {
                    sources.push(p.to_string());
                }
            }
        }
    }
    let service = state.search();
    match service
        .save_reasoning_outcome(actor, &project_name, &question, &outcome_text, &sources)
        .await
    {
        Ok(()) => text_result("Reasoning outcome saved and structural reinforcement applied."),
        Err(e) => error_result(format!("Failed to save reasoning outcome: {e}")),
    }
}

/// Scenario: memory_add
async fn memory_add(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let content = get_string_arg(args, "content");
    if content.is_empty() {
        return error_result("Argument 'content' is required");
    }
    let mut tags = Vec::new();
    if !get_string_arg(args, "tags").is_empty() {
        for t in get_string_arg(args, "tags").split(',') {
            let t = t.trim();
            if !t.is_empty() {
                tags.push(t.to_string());
            }
        }
    }
    let mut source_refs = Vec::new();
    if !get_string_arg(args, "source_refs").is_empty() {
        source_refs = ibis_db::ids::split_record_id_list(&get_string_arg(args, "source_refs"));
    }
    let mut embedding: Vec<f64> = Vec::new();
    if !get_string_arg(args, "embedding").is_empty() {
        match serde_json::from_str::<Vec<f64>>(&get_string_arg(args, "embedding")) {
            Ok(v) => embedding = v,
            Err(err) => return error_result(format!("invalid embedding JSON: {err}")),
        }
    }
    let confidence = args.get("confidence").and_then(Value::as_f64);
    let project_name = match resolve_project(state, &get_string_arg(args, "project_name")) {
        Ok(p) => p,
        Err(e) => return e,
    };

    // Layer 3 git binding: resolve the live workspace so file-anchored
    // claims can follow the dirty-tree policy; empty on failure.
    let cfg = state.config();
    let workspace_root = ibis_core::workspace::resolve(&cfg, &project_name)
        .map(|r| r.path)
        .unwrap_or_default();
    let mut anchor_mode = get_string_arg(args, "anchor_mode");
    if anchor_mode.is_empty() {
        anchor_mode = if cfg.runtime_mode == "server" {
            "require_clean".to_string()
        } else {
            "worktree".to_string()
        };
    }

    let mut params = AddMemoryParams {
        project_name,
        kind: get_string_arg(args, "kind"),
        title: get_string_arg(args, "title"),
        content,
        tags,
        status: get_string_arg(args, "status"),
        confidence,
        visibility: get_string_arg(args, "visibility"),
        owner: get_string_arg(args, "actor"),
        branch: get_string_arg(args, "branch"),
        valid_from: get_string_arg(args, "valid_from"),
        valid_until: get_string_arg(args, "valid_until"),
        derived_from: source_refs,
        supersedes: get_string_arg(args, "supersedes"),
        details: match parse_json_object_arg(args, "details") {
            Ok(v) => v,
            Err(e) => return e,
        },
        embedding,
        provenance_tool: "memory_add".to_string(),
        provenance_source_hash: get_string_arg(args, "source_hash"),
        provenance_source_path: get_string_arg(args, "source_path"),
        workspace_root,
        anchor_mode,
        introduced_in_oid: get_string_arg(args, "introduced_in"),
        // WQ-9 T2.4: the MCP write feeds the fast loop and may queue a
        // reflection task. Internal callers keep the hook off.
        dynamics: true,
        // WQ-9 T4.1/T4.2: explicit dynamics knobs (empty/None = defaults).
        tier: get_string_arg(args, "tier"),
        pin: args.get("pin").and_then(Value::as_bool),
        decay_rate: args.get("decay_rate").and_then(Value::as_f64),
        ..Default::default()
    };
    let service = state.search();
    let (id, dynamics) = match service.add_memory_with_outcome(actor, &mut params).await {
        Ok(outcome) => outcome,
        Err(e) => return error_result(format!("memory_add failed: {e}")),
    };
    state.maybe_project_memory(&params.project_name).await;
    let kind = params.kind.trim();
    let kind = if kind.is_empty() { "fact" } else { kind };
    fire_memory_changed(state, &id, kind, &params.title).await;
    // WQ-15: the live Activity view sees the new memory immediately.
    crate::activity::global().memory_added(
        &id,
        kind,
        &params.title,
        Some(params.project_name.as_str()),
    );
    if let Some(dynamics) = &dynamics {
        enqueue_reflection(state, &params.project_name, dynamics, &params.owner).await;
    }
    // F0.7: the Memory Curator app rides along (`_meta.ui.resourceUri`);
    // the JSON text block stays the guaranteed degradation path. The dynamics
    // fields are additive: they appear only when the pipeline ran.
    let mut payload = json!({ "id": id, "status": "created" });
    if let Some(dynamics) = &dynamics {
        payload["tier"] = json!(dynamics.tier);
        payload["surprise"] = json!(dynamics.combined_surprise.unwrap_or(0.0));
        payload["momentum"] = json!(dynamics.momentum.unwrap_or(0.0));
        payload["reflection_queued"] = json!(dynamics.reflection_queued);
    }
    with_ui_meta(text_result(payload.to_string()))
}

/// WQ-9 T2.4: enqueue the `memory_reflect` task the ingest hook requested
/// (the cooldown claim already happened inside the hook; the project cap and
/// the UNIQUE `active_key` barrier live in [`crate::tasks::enqueue_reflection`]).
async fn enqueue_reflection(
    state: &Arc<AppState>,
    project: &str,
    dynamics: &ibis_search::memory::dynamics::ingest::DynamicsEventOutcome,
    actor: &str,
) {
    let Some(tasks) = state.tasks() else {
        tracing::warn!(
            "memory_reflect: no task store for cluster {} (reflection dropped)",
            dynamics.cluster_id
        );
        return;
    };
    let max_tasks = state.search().dynamics.reflection.max_tasks_per_project;
    crate::tasks::enqueue_reflection(tasks.as_ref(), project, dynamics, actor, max_tasks).await;
}

/// Scenario: memory_bootstrap_git_store
async fn memory_bootstrap_git_store(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let project_name = match resolve_project(state, &get_string_arg(args, "project_name")) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let cfg = state.config();
    let resolved = match ibis_core::workspace::resolve(&cfg, &project_name) {
        Ok(r) if !r.path.trim().is_empty() => r,
        _ => {
            return error_result(format!("no repository resolved for project {project_name}"));
        }
    };
    let service = state.search();
    match service
        .bootstrap_claim_store(
            actor,
            &resolved.path,
            &project_name,
            bool_arg(args, "dry_run"),
        )
        .await
    {
        Ok(result) => json_result(&result),
        Err(e) => error_result(format!("memory_bootstrap_git_store failed: {e}")),
    }
}

/// Scenario: memory_rebuild_git_notes
async fn memory_rebuild_git_notes(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
) -> ToolResult {
    let project_name = match resolve_project(state, &get_string_arg(args, "project_name")) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let cfg = state.config();
    let resolved = match ibis_core::workspace::resolve(&cfg, &project_name) {
        Ok(r) if !r.path.trim().is_empty() => r,
        _ => {
            return error_result(format!("no repository resolved for project {project_name}"));
        }
    };
    let service = state.search();
    match service
        .rebuild_git_notes(&resolved.path, &project_name, bool_arg(args, "dry_run"))
        .await
    {
        Ok(result) => json_result(&result),
        Err(e) => error_result(format!("memory_rebuild_git_notes failed: {e}")),
    }
}

/// Scenario: as_of_project with the degraded-claim-read log
/// hook (PR #34).
async fn as_of_project(state: &Arc<AppState>, args: &serde_json::Map<String, Value>) -> ToolResult {
    let display_name = get_string_arg(args, "project_name");
    if display_name.is_empty() {
        return error_result("Argument 'project_name' is required");
    }
    let project_name = state.project_key(&display_name);
    let reference = get_string_arg(args, "ref");
    if reference.is_empty() {
        return error_result("Argument 'ref' is required");
    }
    let mut projection = get_string_arg(args, "projection");
    if projection.is_empty() {
        projection = "claims".to_string();
    }
    match projection.as_str() {
        "claims" | "code" | "both" => {}
        other => {
            return error_result(format!(
                "projection {other:?} not available (claims | code | both)"
            ));
        }
    }
    let cfg = state.config();
    let resolved = match ibis_core::workspace::resolve(&cfg, &display_name) {
        Ok(r) => r,
        Err(err) => {
            return error_result(format!(
                "workspace not resolvable for {display_name}: {err}"
            ));
        }
    };
    let actor = get_string_arg(args, "actor");
    let mut payload = serde_json::Map::new();
    payload.insert("projection".into(), json!(projection));
    let service = state.search();
    if projection == "claims" || projection == "both" {
        let (claims, truncated, as_of_ref) = match service
            .as_of_claims(&project_name, &resolved.path, &reference, &actor)
            .await
        {
            Ok(v) => v,
            Err(e) => return error_result(format!("as_of_project failed: {e}")),
        };
        payload.insert(
            "claims".into(),
            serde_json::to_value(&claims).unwrap_or_default(),
        );
        payload.insert("count".into(), json!(claims.len()));
        payload.insert("truncated".into(), json!(truncated));
        payload.insert("as_of_ref".into(), json!(as_of_ref));
        // Clone-only degraded mode (the claim-store addendum).
        if service.db.is_none() {
            payload.insert("degraded".into(), json!(true));
            log_degraded_claim_read(
                "as_of_project",
                &project_name,
                &format!(", ref={as_of_ref}"),
                claims.len(),
            );
        }
    }
    if projection == "code" || projection == "both" {
        let query = get_string_arg(args, "query");
        let code = match service.as_of_code(&query, &resolved.path, &reference).await {
            Ok(v) => v,
            Err(e) => return error_result(format!("as_of_project code failed: {e}")),
        };
        let as_of_ref = code
            .first()
            .map(|c| c.as_of_ref.clone())
            .unwrap_or_default();
        payload.insert(
            "code".into(),
            serde_json::to_value(&code).unwrap_or_default(),
        );
        if !payload.contains_key("as_of_ref") && !code.is_empty() {
            payload.insert("as_of_ref".into(), json!(as_of_ref));
        }
        if !payload.contains_key("count") {
            payload.insert("count".into(), json!(code.len()));
        }
    }
    let value = Value::Object(payload);
    json_result(&value)
}

/// Scenario: memory_search
async fn memory_search(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let query = get_string_arg(args, "query");
    if query.is_empty() {
        return error_result("Argument 'query' is required");
    }
    let mut kinds = Vec::new();
    if !get_string_arg(args, "kind").is_empty() {
        kinds = get_string_arg(args, "kind")
            .split(',')
            .map(String::from)
            .collect();
    }
    let mut tags = Vec::new();
    if !get_string_arg(args, "tags").is_empty() {
        tags = get_string_arg(args, "tags")
            .split(',')
            .map(String::from)
            .collect();
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_f64)
        .map(|v| v as usize)
        .unwrap_or(0);
    let service = state.search();
    match service
        .search_memory(
            actor,
            MemorySearchParams {
                // WQ-13 B4: the handler resolves the display name to the
                // assigned repo id before the scope union runs.
                project_name: state.project_key(&get_string_arg(args, "project_name")),
                query,
                kinds,
                status: get_string_arg(args, "status"),
                visibility: get_string_arg(args, "visibility"),
                tags,
                details: match parse_json_object_arg(args, "details") {
                    Ok(Some(serde_json::Value::Object(map))) => map,
                    Ok(_) => serde_json::Map::new(),
                    Err(e) => return e,
                },
                review: get_string_arg(args, "review"),
                limit,
                actor: get_string_arg(args, "actor"),
                session_key: get_string_arg(args, "session_id"),
                tiers: tiers_arg(args),
                min_weight: args.get("min_weight").and_then(Value::as_f64),
                include_dynamics: args.get("include_dynamics").and_then(Value::as_bool),
                skip_budget: false,
                scope: get_string_arg(args, "scope"),
                include_archived: bool_arg(args, "include_archived"),
            },
        )
        .await
    {
        // F0.7: textual JSON output stays, the app linkage rides in `_meta`.
        Ok(results) => with_ui_meta(json_result(&results)),
        Err(e) => error_result(format!("memory_search failed: {e}")),
    }
}

/// Scenario: memory_list — metadata browse without embeddings (the memory
/// tree expands kind nodes with this instead of paying one Ollama embedding
/// per kind; browse is a list, not a semantic search).
async fn memory_list(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let mut kinds = Vec::new();
    if !get_string_arg(args, "kind").is_empty() {
        kinds = get_string_arg(args, "kind")
            .split(',')
            .map(String::from)
            .collect();
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_f64)
        .map(|v| v as usize)
        .unwrap_or(0);
    let service = state.search();
    match service
        .list_memories(
            actor,
            MemoryListParams {
                // WQ-13 B4: the handler resolves the display name to the
                // assigned repo id before the scope union runs.
                project_name: state.project_key(&get_string_arg(args, "project_name")),
                kinds,
                status: get_string_arg(args, "status"),
                visibility: get_string_arg(args, "visibility"),
                store: get_string_arg(args, "store"),
                workstream: get_string_arg(args, "workstream"),
                review: get_string_arg(args, "review"),
                limit,
                actor: get_string_arg(args, "actor"),
                tiers: tiers_arg(args),
                scope: get_string_arg(args, "scope"),
                include_archived: bool_arg(args, "include_archived"),
            },
        )
        .await
    {
        Ok(results) => json_result(&results),
        Err(e) => error_result(format!("memory_list failed: {e}")),
    }
}

/// Scenario: memory_review (WQ-12 T1.3) — the review queue and the human
/// accept/archive actions. `action=list` (default) returns pending rows;
/// `accept`/`archive` are governance actions on `details.review`/`status`,
/// idempotent on replay.
async fn memory_review(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let raw_action = get_string_arg(args, "action");
    let action = if raw_action.trim().is_empty() {
        "list".to_string()
    } else {
        raw_action
    };
    if action.trim().eq_ignore_ascii_case("list") {
        let mut kinds = Vec::new();
        if !get_string_arg(args, "kind").is_empty() {
            kinds = get_string_arg(args, "kind")
                .split(',')
                .map(String::from)
                .collect();
        }
        let limit = args
            .get("limit")
            .and_then(Value::as_f64)
            .map(|v| v as usize)
            .unwrap_or(0);
        return match state
            .search()
            .list_memories(
                actor,
                MemoryListParams {
                    project_name: state.project_key(&get_string_arg(args, "project_name")),
                    kinds,
                    status: "current".to_string(),
                    visibility: String::new(),
                    store: String::new(),
                    workstream: String::new(),
                    review: "pending".to_string(),
                    limit,
                    actor: get_string_arg(args, "actor"),
                    tiers: Vec::new(),
                    scope: String::new(),
                    include_archived: false,
                },
            )
            .await
        {
            Ok(memories) => json_result(&json!({
                "action": "list",
                "review": "pending",
                "count": memories.len(),
                "memories": memories,
            })),
            Err(e) => error_result(format!("memory_review list failed: {e}")),
        };
    }
    let Some(action) = ReviewAction::parse(&action) else {
        return error_result("Argument 'action' must be list, accept, or archive");
    };
    let id = get_string_arg(args, "id");
    if id.is_empty() {
        return error_result("Argument 'id' is required for action=accept|archive");
    }
    let confidence = args.get("confidence").and_then(Value::as_f64);
    match state
        .search()
        .review_memory(
            actor,
            &id,
            action,
            &get_string_arg(args, "note"),
            &get_string_arg(args, "evidence"),
            confidence,
            &get_string_arg(args, "actor"),
        )
        .await
    {
        Ok(outcome) => json_result(&outcome),
        Err(e) => error_result(format!("memory_review failed: {e}")),
    }
}

/// Scenario: memory_promote (WQ-12 T1.3) — evidence-gated promotion. Never
/// deletes or supersedes; the strict path is `memory_promote`, the human
/// override is `memory_review(action=accept)`.
async fn memory_promote(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let id = get_string_arg(args, "id");
    if id.is_empty() {
        return error_result("Argument 'id' is required");
    }
    let confidence = args.get("confidence").and_then(Value::as_f64);
    match state
        .search()
        .promote_memory(
            actor,
            MemoryPromoteParams {
                id,
                confidence,
                reason: get_string_arg(args, "reason"),
                evidence: get_string_arg(args, "evidence"),
                actor: get_string_arg(args, "actor"),
            },
        )
        .await
    {
        Ok(outcome) => json_result(&outcome),
        Err(e) => error_result(format!("memory_promote failed: {e}")),
    }
}

/// Scenario: memory_workstreams — F4 §A.3 Workstreams view roots: the
/// workstream rows with their current-member counts, most recently touched
/// first; read-only browse without embeddings (no args).
async fn memory_workstreams(state: &Arc<AppState>, actor: &ActorContext) -> ToolResult {
    match state.search().list_workstreams(actor).await {
        Ok(rows) => json_result(&rows),
        Err(e) => error_result(format!("memory_workstreams failed: {e}")),
    }
}

/// Scenario: memory_expand
async fn memory_expand(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let id = get_string_arg(args, "id");
    if id.is_empty() {
        return error_result("Argument 'id' is required");
    }
    ibis_ai::Metrics::global().record_expand();
    let depth = args
        .get("depth")
        .and_then(Value::as_f64)
        .map(|v| v as usize)
        .unwrap_or(1);
    let service = state.search();
    match service
        .memory_expand(actor, &id, depth, &get_string_arg(args, "actor"))
        .await
    {
        // F0.7: textual JSON output stays, the app linkage rides in `_meta`.
        Ok(expansion) => with_ui_meta(json_result(&expansion)),
        Err(e) => error_result(format!("memory_expand failed: {e}")),
    }
}

/// Scenario: memory_update
async fn memory_update(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let id = get_string_arg(args, "id");
    if id.is_empty() {
        return error_result("Argument 'id' is required");
    }
    let mut params = MemoryUpdateParams {
        id: id.clone(),
        actor: get_string_arg(args, "actor"),
        ..Default::default()
    };
    if !get_string_arg(args, "content").is_empty() {
        params.content = Some(get_string_arg(args, "content"));
    }
    if !get_string_arg(args, "title").is_empty() {
        params.title = Some(get_string_arg(args, "title"));
    }
    if !get_string_arg(args, "kind").is_empty() {
        params.kind = Some(get_string_arg(args, "kind"));
    }
    if !get_string_arg(args, "status").is_empty() {
        params.status = Some(get_string_arg(args, "status"));
    }
    // WQ-9 T4.2: explicit dynamics knobs.
    if let Some(pin) = args.get("pin").and_then(Value::as_bool) {
        params.pinned = Some(pin);
    }
    if !get_string_arg(args, "tier").is_empty() {
        params.tier = Some(get_string_arg(args, "tier"));
    }
    if let Some(decay_rate) = args.get("decay_rate").and_then(Value::as_f64) {
        params.decay_rate = Some(decay_rate);
    }
    if let Some(v) = args.get("confidence").and_then(Value::as_f64) {
        params.confidence = Some(v);
    }
    if !get_string_arg(args, "tags").is_empty() {
        params.tags = Some(
            get_string_arg(args, "tags")
                .split(',')
                .map(String::from)
                .collect(),
        );
    }
    if !get_string_arg(args, "visibility").is_empty() {
        params.visibility = Some(get_string_arg(args, "visibility"));
    }
    if args.contains_key("valid_until") {
        params.valid_until = Some(get_string_arg(args, "valid_until"));
    }
    match parse_json_object_arg(args, "details") {
        Ok(Some(details)) => params.details = Some(details),
        Ok(None) => {}
        Err(e) => return e,
    }
    let service = state.search();
    if let Err(e) = service.update_memory(actor, params).await {
        return error_result(format!("memory_update failed: {e}"));
    }
    state.maybe_project_memory("").await;
    notify_memory_changed(state, &id).await;
    text_result(json!({ "id": id, "status": "updated" }).to_string())
}

/// Scenario: memory_delete
async fn memory_delete(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let id = get_string_arg(args, "id");
    if id.is_empty() {
        return error_result("Argument 'id' is required");
    }
    let hard = bool_arg(args, "hard");
    // Resolve the URI identity before the mutation: a hard delete leaves no
    // record to look up afterwards.
    let identity = memory_identity(state, &id).await;
    let service = state.search();
    match service
        .memory_delete(actor, &id, hard, &get_string_arg(args, "actor"))
        .await
    {
        Ok(status) => {
            if let Some((kind, title)) = identity {
                fire_memory_changed(state, &id, &kind, &title).await;
            }
            text_result(json!({ "id": id, "status": status }).to_string())
        }
        Err(e) => error_result(format!("memory_delete failed: {e}")),
    }
}

/// Scenario: memory_history
async fn memory_history(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let id = get_string_arg(args, "id");
    if id.is_empty() {
        return error_result("Argument 'id' is required");
    }
    let depth = args
        .get("depth")
        .and_then(Value::as_f64)
        .map(|v| v as usize)
        .unwrap_or(1);
    let service = state.search();
    match service
        .memory_history(actor, &id, depth, &get_string_arg(args, "actor"))
        .await
    {
        Ok(history) => json_result(&history),
        Err(e) => error_result(format!("memory_history failed: {e}")),
    }
}

/// Scenario: store_rule
async fn store_rule(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let title = get_string_arg(args, "title");
    let content = get_string_arg(args, "content");
    if title.is_empty() || content.is_empty() {
        return error_result("Arguments 'title' and 'content' are required");
    }
    let project_name = match resolve_project(state, &get_string_arg(args, "project_name")) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let tags: Vec<String> = if get_string_arg(args, "tags").is_empty() {
        Vec::new()
    } else {
        get_string_arg(args, "tags")
            .split(',')
            .map(String::from)
            .collect()
    };
    let service = state.search();
    match service
        .store_rule(
            actor,
            &project_name,
            &title,
            &content,
            &tags,
            &get_string_arg(args, "branch"),
            &get_string_arg(args, "actor"),
        )
        .await
    {
        Ok(id) => {
            fire_memory_changed(state, &id, "rule", &title).await;
            text_result(json!({ "id": id, "status": "created" }).to_string())
        }
        Err(e) => error_result(format!("store_rule failed: {e}")),
    }
}

/// Scenario: get_rules
async fn get_rules(state: &Arc<AppState>, args: &serde_json::Map<String, Value>) -> ToolResult {
    let tags: Vec<String> = if get_string_arg(args, "tags").is_empty() {
        Vec::new()
    } else {
        get_string_arg(args, "tags")
            .split(',')
            .map(String::from)
            .collect()
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_f64)
        .map(|v| v as usize)
        .unwrap_or(0);
    let service = state.search();
    match service
        .get_rules(
            // WQ-13 B4: read paths resolve the display name to the assigned
            // repo id before the scope union.
            &state.project_key(&get_string_arg(args, "project_name")),
            &get_string_arg(args, "query"),
            &tags,
            limit,
        )
        .await
    {
        Ok(rules) => json_result(&rules),
        Err(e) => error_result(format!("get_rules failed: {e}")),
    }
}

/// Scenario: set_working_state
async fn set_working_state(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let content = get_string_arg(args, "content");
    if content.is_empty() {
        return error_result("Argument 'content' is required");
    }
    let project_name = match resolve_project(state, &get_string_arg(args, "project_name")) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let service = state.search();
    match service
        .set_working_state(
            actor,
            &project_name,
            &get_string_arg(args, "branch"),
            &content,
            &get_string_arg(args, "actor"),
        )
        .await
    {
        Ok(id) => {
            fire_memory_changed(state, &id, "working_state", "").await;
            text_result(json!({ "id": id, "status": "set" }).to_string())
        }
        Err(e) => error_result(format!("set_working_state failed: {e}")),
    }
}

/// Scenario: get_working_state
async fn get_working_state(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let service = state.search();
    match service
        .get_working_state(
            actor,
            // WQ-13 B6: read paths resolve the display name to the assigned
            // repo id; a display name is not an identity.
            &state.project_key(&get_string_arg(args, "project_name")),
            &get_string_arg(args, "branch"),
            &get_string_arg(args, "actor"),
        )
        .await
    {
        Ok(mem) => {
            let found = mem.is_some();
            json_result(&json!({ "found": found, "memory": mem }))
        }
        Err(e) => error_result(format!("get_working_state failed: {e}")),
    }
}

/// Scenario: recent_failures
async fn recent_failures(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
) -> ToolResult {
    let kinds: Vec<String> = if get_string_arg(args, "kind").is_empty() {
        Vec::new()
    } else {
        get_string_arg(args, "kind")
            .split(',')
            .map(String::from)
            .collect()
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_f64)
        .map(|v| v as usize)
        .unwrap_or(0);
    let service = state.search();
    let project_name = get_string_arg(args, "project_name");
    match service
        .recent_failures(&ibis_search::memory::queries::RecentFailuresParams {
            project_name: project_name.clone(),
            // WQ-13 B4: the memory channel reads the assigned repo's scope
            // union; the log channel keeps the display name.
            repo_id: state.project_key(&project_name),
            kinds,
            since: get_string_arg(args, "since"),
            review: get_string_arg(args, "review"),
            limit,
            ..Default::default()
        })
        .await
    {
        Ok(results) => json_result(&results),
        Err(e) => error_result(format!("recent_failures failed: {e}")),
    }
}

/// Scenario: why_changed
async fn why_changed(state: &Arc<AppState>, args: &serde_json::Map<String, Value>) -> ToolResult {
    let limit = args
        .get("limit")
        .and_then(Value::as_f64)
        .map(|v| v as usize)
        .unwrap_or(0);
    let service = state.search();
    let project_name = get_string_arg(args, "project_name");
    match service
        .why_changed(&ibis_search::memory::queries::WhyChangedParams {
            project_name: project_name.clone(),
            // WQ-13 B4: the provenance memory channel reads the assigned
            // repo's scope union; the commit channel keeps the display name
            // (ingest still writes legacy repo ids until B6).
            repo_id: state.project_key(&project_name),
            file_path: get_string_arg(args, "file_path"),
            symbol_name: get_string_arg(args, "symbol_name"),
            issue_id: get_string_arg(args, "issue_id"),
            limit,
        })
        .await
    {
        Ok(res) => json_result(&res),
        Err(e) => error_result(format!("why_changed failed: {e}")),
    }
}

/// Scenario: load_session_context
async fn load_session_context(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let service = state.search();
    let project_name = state.project_key(&get_string_arg(args, "project_name"));
    match service
        .load_session_context(
            actor,
            &project_name,
            &get_string_arg(args, "branch"),
            &get_string_arg(args, "actor"),
            &get_string_arg(args, "session_id"),
        )
        .await
    {
        Ok(sess) => json_result(&sess),
        Err(e) => error_result(format!("load_session_context failed: {e}")),
    }
}

/// Scenario: capture_observation
async fn capture_observation(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let text = get_string_arg(args, "text");
    if text.is_empty() {
        return error_result("Argument 'text' is required");
    }
    let project_arg = get_string_arg(args, "project_name");
    let project_name = match resolve_project(state, &project_arg) {
        Ok(p) => p,
        Err(e) => return e,
    };
    // WQ-13 B2: per-capture commit. An explicit argument wins; otherwise the
    // server's last-known repo session (init_project/update_project_status).
    let (server_commit, server_branch) =
        repo_session_commit_branch(state, &project_arg, &project_name);
    let explicit_commit = get_string_arg(args, "commit");
    let commit = if explicit_commit.trim().is_empty() {
        server_commit
    } else {
        explicit_commit
    };
    // E15.5: optional structured evidence. Parsed before any write so an
    // invalid payload never leaves a partial capture behind.
    let citations = match ibis_search::memory::capture::parse_citations_json(&get_string_arg(
        args,
        "citations_json",
    )) {
        Ok(citations) => citations,
        Err(e) => return error_result(e),
    };
    let service = state.search();
    match service
        .capture_observation_with_outcome(
            actor,
            &CaptureObservationParams {
                project_name: project_name.clone(),
                text,
                source: get_string_arg(args, "source"),
                session_id: get_string_arg(args, "session_id"),
                harness: get_string_arg(args, "harness"),
                commit,
                branch: server_branch,
                turn_id: get_string_arg(args, "turn_id"),
                anchor_refs: {
                    let raw = get_string_arg(args, "anchor_refs");
                    raw.split(',')
                        .map(|anchor| anchor.trim().to_string())
                        .filter(|anchor| !anchor.is_empty())
                        .collect()
                },
                owner: get_string_arg(args, "actor"),
                citations,
            },
        )
        .await
    {
        Ok((id, dynamics)) => {
            fire_memory_changed(state, &id, "observation", "").await;
            let mut payload = json!({ "id": id, "status": "captured" });
            if let Some(dynamics) = &dynamics {
                enqueue_reflection(
                    state,
                    &project_name,
                    dynamics,
                    &get_string_arg(args, "actor"),
                )
                .await;
                payload["tier"] = json!(dynamics.tier);
                payload["surprise"] = json!(dynamics.combined_surprise.unwrap_or(0.0));
                payload["momentum"] = json!(dynamics.momentum.unwrap_or(0.0));
                payload["reflection_queued"] = json!(dynamics.reflection_queued);
            }
            text_result(payload.to_string())
        }
        Err(e) => error_result(format!("capture_observation failed: {e}")),
    }
}

/// Scenario: capture_session_delta (WQ-12 T0.2).
///
/// The dedicated tool keeps the deterministic digest contract separate from
/// `capture_observation`: transcript parsing, `capture_hash` idempotency,
/// redaction and the `details.capture=session_delta` shape are all explicit.
async fn capture_session_delta(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    const MAX_TRANSCRIPT_BYTES: usize = 2 * 1024 * 1024;

    let project_arg = get_string_arg(args, "project_name");
    let transcript = get_string_arg(args, "transcript");
    let digest_input = get_string_arg(args, "digest");
    if transcript.len() > MAX_TRANSCRIPT_BYTES {
        return error_result(format!(
            "'transcript' is larger than {MAX_TRANSCRIPT_BYTES} bytes; capture refuses unbounded input"
        ));
    }
    // WQ-12 hooks: the CLI injects the repo snapshot into the transcript. When
    // the caller did not pin a project (a plugin hook cannot know the display
    // name), resolve it from that root instead of failing on the
    // multi-project ambiguity.
    let workspace = if project_arg.trim().is_empty() && !transcript.is_empty() {
        transcript_workspace_root(&transcript).unwrap_or_default()
    } else {
        String::new()
    };
    let project_name =
        match state.resolve_memory_write_project_for_workspace(&project_arg, &workspace) {
            Ok(name) => name,
            Err(e) => return error_result(e),
        };
    // WQ-13 B2: server-side fallback when the digest has no REPO block; the
    // snapshot head/base_head wins inside the capture core when present.
    let (server_commit, server_branch) =
        repo_session_commit_branch(state, &project_arg, &project_name);
    if !transcript.is_empty() && !digest_input.is_empty() {
        return error_result("Provide only one of 'transcript' or 'digest'");
    }
    if transcript.is_empty() && digest_input.is_empty() {
        return error_result(
            "Provide 'transcript' (canonical JSONL or native harness) or 'digest'",
        );
    }

    let turn_id = get_string_arg(args, "turn_id");
    let requested_session = get_string_arg(args, "session_id");
    let requested_harness = get_string_arg(args, "harness");
    let service = state.search();
    let (digest, files, tool_events, completed, built_session, built_harness) =
        if !transcript.is_empty() {
            let requested = Harness::parse(&requested_harness);
            let read = match read_harness_transcript(
                &transcript,
                requested,
                &requested_session,
                Some(&project_name),
            ) {
                Ok(read) => read,
                Err(e) => return error_result(e),
            };
            let built = match build_session_digest(&read.events, &service.capture, &turn_id) {
                Ok(built) => built,
                Err(e) => return error_result(e),
            };
            (
                built.text,
                built.files_touched,
                built.tool_events,
                built.completed,
                built.session_id,
                read.harness.as_str().to_string(),
            )
        } else {
            let files = match json_string_array_arg(args, "files_touched_json") {
                Ok(files) => files,
                Err(e) => return error_result(e),
            };
            let tool_events = match json_string_array_arg(args, "tool_events_json") {
                Ok(events) => events,
                Err(e) => return error_result(e),
            };
            let completed = args
                .get("completed")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            (
                digest_input,
                files,
                tool_events,
                completed,
                String::new(),
                String::new(),
            )
        };

    let session_id = if requested_session.is_empty() {
        built_session
    } else {
        requested_session
    };
    if session_id.is_empty() {
        return error_result("Argument 'session_id' is required");
    }
    let harness = if requested_harness.is_empty() {
        built_harness
    } else {
        requested_harness
    };

    match service
        .capture_session_delta(
            actor,
            &SessionCaptureParams {
                project_name: project_name.clone(),
                harness,
                session_id,
                turn_id,
                digest,
                files_touched: files,
                tool_events,
                completed,
                source: get_string_arg(args, "source"),
                owner: get_string_arg(args, "actor"),
                visibility: get_string_arg(args, "visibility"),
                commit: server_commit,
                branch: server_branch,
                close_session: args
                    .get("close_session")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
        )
        .await
    {
        Ok(outcome) if outcome.disabled => {
            let (status, reason) = if outcome.skipped {
                (
                    "skipped",
                    "memory.capture.mode=signals (no fast-path signal matched)",
                )
            } else {
                ("disabled", "memory.capture.mode=off")
            };
            text_result(
                json!({
                    "id": "",
                    "status": status,
                    "reason": reason,
                })
                .to_string(),
            )
        }
        Ok(outcome) if outcome.duplicate => text_result(
            json!({
                "id": outcome.id,
                "status": "duplicate",
                "capture_hash": outcome.capture_hash,
                "redactions": outcome.redactions,
            })
            .to_string(),
        ),
        Ok(outcome) => {
            fire_memory_changed(state, &outcome.id, "observation", "").await;
            // WQ-12 T0.4: plugin-only topology — schedule a bounded one-shot
            // consolidation with the WQ-10 duty lease. The gate inside the
            // task is a no-op when a daemon answers or the runtime is not a
            // plugin child; capture never waits on it.
            crate::consolidation::spawn_plugin_fallback(state, &project_name);
            let mut payload = json!({
                "id": outcome.id,
                "status": "captured",
                "capture_hash": outcome.capture_hash,
                "redactions": outcome.redactions,
                "priority": outcome.priority,
                "signals": outcome.signals,
            });
            if let Some(dynamics) = &outcome.dynamics {
                enqueue_reflection(
                    state,
                    &project_name,
                    dynamics,
                    &get_string_arg(args, "actor"),
                )
                .await;
                payload["tier"] = json!(dynamics.tier);
                payload["surprise"] = json!(dynamics.combined_surprise.unwrap_or(0.0));
                payload["momentum"] = json!(dynamics.momentum.unwrap_or(0.0));
                payload["reflection_queued"] = json!(dynamics.reflection_queued);
            }
            text_result(payload.to_string())
        }
        Err(e) => error_result(format!("capture_session_delta failed: {e}")),
    }
}

fn json_string_array_arg(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Vec<String>, String> {
    let raw = get_string_arg(args, key);
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Vec<String>>(&raw).map_err(|e| format!("invalid {key}: {e}"))
}

/// Scenario: memory_consolidate : returns immediately, runs
/// detached via tokio::spawn (NEVER tied to the MCP request scope).
async fn memory_consolidate(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    // WQ-13 B6: consolidation runs over the assigned repo id.
    let project_name = state.project_key(&get_string_arg(args, "project_name"));
    let max_items = args
        .get("max_items")
        .and_then(Value::as_f64)
        .filter(|v| *v > 0.0)
        .map(|v| v as usize)
        .unwrap_or(20);
    let Some(tasks) = state.tasks() else {
        return error_result("database not connected".to_string());
    };
    let max_summaries = state
        .config()
        .ai
        .observations
        .max_llm_summaries_per_pass
        .max(1) as usize;
    // F6: the explicit tool is the safe path. Its default floor is the
    // configured `ai.consolidation.safe_merge_similarity` (0.90), never the
    // looser daemon-loop `dup_similarity_min` (0.80); an explicit
    // `similarity_min` argument overrides it for this pass only.
    let requested_similarity = args
        .get("similarity_min")
        .and_then(Value::as_f64)
        .map(|value| value.clamp(0.0, 1.0));
    let similarity_min = requested_similarity.unwrap_or_else(|| {
        state
            .config()
            .ai
            .consolidation
            .safe_merge_similarity
            .clamp(0.0, 1.0)
    });
    let actor = actor.actor.as_deref().unwrap_or("local");
    // WQ-9 T4.2: the additive `mode`/`cluster_id` surface. `full` (default)
    // and `tickets` run the consolidation pass (ticket signals are part of
    // it); `surprise` runs one reflection for `cluster_id`.
    let mode = get_string_arg(args, "mode").trim().to_lowercase();
    let cluster_id = get_string_arg(args, "cluster_id");
    if !mode.is_empty() && !matches!(mode.as_str(), "full" | "surprise" | "tickets") {
        return error_result(format!(
            "mode must be full, surprise or tickets, got {mode:?}"
        ));
    }
    if mode == "surprise" {
        if cluster_id.trim().is_empty() {
            return error_result("mode=surprise requires cluster_id");
        }
        let state = state.clone();
        let tasks = tasks.clone();
        let project = project_name.clone();
        let cluster_id = cluster_id.trim().to_string();
        let cluster_for_log = cluster_id.clone();
        tokio::spawn(async move {
            let optimizer = crate::consolidation::build_optimizer(&state);
            match tasks
                .run_reflection(&optimizer, &project, &cluster_id, None, None)
                .await
            {
                Ok(outcome) => tracing::info!("memory_consolidate surprise: {outcome:?}"),
                Err(err) => tracing::warn!("memory_consolidate surprise failed: {err}"),
            }
        });
        return text_result(format!("Reflection queued for cluster {cluster_for_log}."));
    }
    let new = match NewTask::memory_consolidate_with_similarity(
        &project_name,
        max_items,
        max_summaries,
        actor,
        Some(similarity_min),
    ) {
        Ok(new) => new,
        Err(err) => return error_result(err.to_string()),
    };
    let begin = match tasks.begin(new).await {
        Ok(begin) => begin,
        Err(err) => return error_result(format!("task store: {err}")),
    };
    match begin {
        TaskBegin::AlreadyRunning {
            task_id,
            status,
            attempts,
        } => text_result(format!(
            "A consolidation pass is already running for {project_name} ({task_id}, status {status}, attempt {attempts})."
        )),
        TaskBegin::Claimed(start) => {
            let created = start.created;
            let attempts = start.row.claims;
            let task_id = record_id_to_plain(&start.row.id);
            let project = start
                .row
                .project
                .clone()
                .unwrap_or_else(|| project_name.clone());
            let state = state.clone();
            let tasks = tasks.clone();
            tokio::spawn(async move {
                let optimizer = crate::consolidation::build_optimizer(&state);
                match tasks.execute_project(*start, &optimizer, &project).await {
                    Ok(TaskRunOutcome::Completed { .. }) => {
                        tracing::info!("Memory consolidation completed for {project}");
                        state.maybe_project_memory(&project).await;
                    }
                    Ok(TaskRunOutcome::Failed { error, .. }) => {
                        tracing::error!("Memory consolidation failed for {project}: {error}");
                    }
                    Ok(outcome) => {
                        tracing::info!("Memory consolidation for {project}: {outcome:?}");
                    }
                    Err(err) => tracing::error!("Memory consolidation failed for {project}: {err}"),
                }
            });
            if created {
                text_result(format!(
                    "Consolidation started for up to {max_items} candidate observations at the {similarity_min:.2} safe merge bar ({task_id})."
                ))
            } else {
                text_result(format!(
                    "Resumed consolidation for {project_name} at the {similarity_min:.2} safe merge bar ({task_id}, attempt {attempts})."
                ))
            }
        }
        TaskBegin::Degraded { params, reason } => {
            let state = state.clone();
            let tasks = tasks.clone();
            let project = project_name.clone();
            tokio::spawn(async move {
                let optimizer = crate::consolidation::build_optimizer(&state);
                match tasks
                    .run_degraded_project(&params, &optimizer, &project)
                    .await
                {
                    Ok(TaskRunOutcome::Degraded { .. }) => {
                        state.maybe_project_memory(&project).await;
                    }
                    Ok(outcome) => tracing::info!("Consolidation degraded: {outcome:?}"),
                    Err(err) => tracing::error!("Consolidation degraded failed: {err}"),
                }
            });
            text_result(format!(
                "Consolidation started for up to {max_items} candidate observations at the {similarity_min:.2} safe merge bar (degraded: {reason})."
            ))
        }
    }
}

/// Scenario: memory_share
async fn memory_share(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let id = get_string_arg(args, "id");
    let visibility = get_string_arg(args, "visibility");
    if id.is_empty() || visibility.is_empty() {
        return error_result("Arguments 'id' and 'visibility' are required");
    }
    let service = state.search();
    match service
        .memory_share(
            actor,
            &id,
            &[visibility.clone(), get_string_arg(args, "actor")],
        )
        .await
    {
        Ok(()) => {
            notify_memory_changed(state, &id).await;
            text_result(
                json!({ "id": id, "visibility": visibility, "status": "updated" }).to_string(),
            )
        }
        Err(e) => error_result(format!("memory_share failed: {e}")),
    }
}

/// Scenario: memory_export
async fn memory_export(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let format = get_string_arg(args, "format");
    let service = state.search();
    match service
        .memory_export(
            actor,
            &MemoryExportParams {
                // WQ-13 B6: the export filter is the assigned repo id.
                project_name: state.project_key(&get_string_arg(args, "project_name")),
                kind: get_string_arg(args, "kind"),
                status: get_string_arg(args, "status"),
                visibility: get_string_arg(args, "visibility"),
                format: format.clone(),
                include_dynamics: args
                    .get("include_dynamics")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                actor: get_string_arg(args, "actor"),
            },
        )
        .await
    {
        Ok((items, md)) => {
            if format.to_lowercase() == "markdown" {
                text_result(md)
            } else {
                json_result(&json!({ "count": items.len(), "items": items }))
            }
        }
        Err(e) => error_result(format!("memory_export failed: {e}")),
    }
}

/// Scenario: memory_import
async fn memory_import(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let items_json = get_string_arg(args, "items_json");
    if items_json.is_empty() {
        return error_result("Argument 'items_json' is required");
    }
    let items: Vec<ibis_search::memory::Memory> = match serde_json::from_str(&items_json) {
        Ok(items) => items,
        Err(err) => return error_result(format!("invalid items_json: {err}")),
    };
    let project_name = match resolve_project(state, &get_string_arg(args, "project_name")) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let service = state.search();
    match service
        .memory_import(
            actor,
            &project_name,
            &items,
            &get_string_arg(args, "on_conflict"),
            &get_string_arg(args, "actor"),
            args.get("include_dynamics")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
        .await
    {
        Ok(result) => json_result(&result),
        Err(e) => error_result(format!("memory_import failed: {e}")),
    }
}

/// Scenario: ingest_design_note
async fn ingest_design_note(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let mut tags = Vec::new();
    if !get_string_arg(args, "tags").is_empty() {
        for t in get_string_arg(args, "tags").split(',') {
            let t = t.trim();
            if !t.is_empty() {
                tags.push(t.to_string());
            }
        }
    }
    let mut source_refs = Vec::new();
    if !get_string_arg(args, "source_refs").is_empty() {
        source_refs = ibis_db::ids::split_record_id_list(&get_string_arg(args, "source_refs"));
    }
    let project_name = match resolve_project(state, &get_string_arg(args, "project_name")) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let service = state.search();
    let id = match service
        .ingest_design_note(
            actor,
            &ibis_search::memory::design::IngestDesignNoteParams {
                project_name,
                title: get_string_arg(args, "title"),
                content: get_string_arg(args, "content"),
                path: get_string_arg(args, "path"),
                source_refs,
                tags,
                visibility: get_string_arg(args, "visibility"),
                actor: get_string_arg(args, "actor"),
            },
        )
        .await
    {
        Ok(id) => id,
        Err(e) => return error_result(format!("ingest_design_note failed: {e}")),
    };
    state
        .maybe_project_memory(&get_string_arg(args, "project_name"))
        .await;
    fire_memory_changed(state, &id, "design", &get_string_arg(args, "title")).await;
    text_result(json!({ "id": id, "kind": "design", "status": "created" }).to_string())
}

/// Scenario: memory_insights
async fn memory_insights(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let kinds: Vec<String> = if get_string_arg(args, "kind").is_empty() {
        Vec::new()
    } else {
        get_string_arg(args, "kind")
            .split(',')
            .map(String::from)
            .collect()
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_f64)
        .map(|v| v as usize)
        .unwrap_or(0);
    let service = state.search();
    match service
        .memory_insights(
            actor,
            &MemoryInsightsParams {
                // WQ-13 B6: the insights filter is the assigned repo id.
                project_name: state.project_key(&get_string_arg(args, "project_name")),
                kinds,
                status: get_string_arg(args, "status"),
                limit,
                actor: get_string_arg(args, "actor"),
                use_embeddings: bool_arg(args, "use_embeddings"),
                label_with_ai: bool_arg(args, "label_with_ai"),
            },
        )
        .await
    {
        Ok(result) => json_result(&result),
        Err(e) => error_result(format!("memory_insights failed: {e}")),
    }
}

/// Scenario: knowledge_diff with the degraded log hook.
async fn knowledge_diff(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
) -> ToolResult {
    let project_name = get_string_arg(args, "project_name");
    if project_name.is_empty() {
        return error_result("Argument 'project_name' is required");
    }
    let from_ref = get_string_arg(args, "from_ref");
    let to_ref = get_string_arg(args, "to_ref");
    if from_ref.is_empty() || to_ref.is_empty() {
        return error_result("Arguments 'from_ref' and 'to_ref' are required");
    }
    let max_claims = args
        .get("max_claims")
        .and_then(Value::as_f64)
        .filter(|v| *v > 0.0)
        .map(|v| v as usize)
        .unwrap_or(0);
    let cfg = state.config();
    let resolved = match ibis_core::workspace::resolve(&cfg, &project_name) {
        Ok(r) => r,
        Err(err) => {
            return error_result(format!(
                "workspace not resolvable for {project_name}: {err}"
            ));
        }
    };
    let diff_mode = match get_string_arg(args, "diff_mode").as_str() {
        "since_divergence" => ibis_search::memory::kdiff::DiffMode::SinceDivergence,
        _ => ibis_search::memory::kdiff::DiffMode::Explicit,
    };
    let service = state.search();
    match service
        .knowledge_diff(
            &project_name,
            &resolved.path,
            &from_ref,
            &to_ref,
            &get_string_arg(args, "actor"),
            diff_mode,
            max_claims,
        )
        .await
    {
        Ok(diff) => {
            if diff.degraded {
                log_degraded_claim_read(
                    "knowledge_diff",
                    &project_name,
                    &format!(", from={} to={}", diff.from_ref, diff.to_ref),
                    diff.added_claims.len() + diff.removed_claims.len(),
                );
            }
            json_result(&diff)
        }
        Err(e) => error_result(format!("knowledge_diff failed: {e}")),
    }
}

/// Scenario: ask_project with the degraded log hook.
async fn ask_project(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ActorContext,
) -> ToolResult {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let branch_context = args
        .get("branch_or_commit")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let at_ref = get_string_arg(args, "at_ref");
    // WQ-9 T4.2-R3: optional access-log session key for the HEAD agentic ask.
    let session_id = get_string_arg(args, "session_id");
    let service = state.search();

    if !at_ref.is_empty() {
        let display_name = get_string_arg(args, "project_name");
        if display_name.is_empty() {
            return error_result("project_name is required with at_ref");
        }
        let project_name = state.project_key(&display_name);
        let cfg = state.config();
        let resolved = match ibis_core::workspace::resolve(&cfg, &display_name) {
            Ok(r) => r,
            Err(err) => {
                return error_result(format!(
                    "workspace not resolvable for {display_name}: {err}"
                ));
            }
        };
        let results = match service
            .ask_project_at_ref(
                actor,
                &query,
                &project_name,
                &resolved.path,
                &at_ref,
                &get_string_arg(args, "actor"),
            )
            .await
        {
            Ok(r) => r,
            Err(e) => return error_result(format!("as_of search failed: {e}")),
        };
        // Clone-only degraded mode (the claim-store addendum).
        if service.db.is_none() {
            let served = results
                .iter()
                .filter(|r| r.source_kind == "claim_file")
                .count();
            let payload = json!({ "degraded": true, "results": results });
            log_degraded_claim_read(
                "ask_project",
                &project_name,
                &format!(", ref={at_ref}"),
                served,
            );
            return json_result(&payload);
        }
        return json_result(&results);
    }

    match service
        .ask_project_agentic_with_session(&query, &branch_context, &session_id)
        .await
    {
        Ok(result) => json_result(&result),
        Err(e) => error_result(format!("Search failed: {e}")),
    }
}

/// Scenario: analyze_blast_radius
async fn analyze_blast_radius(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
) -> ToolResult {
    let repo_name = get_string_arg(args, "repo_name");
    let file_path = get_string_arg(args, "file_path");
    let symbol_name = get_string_arg(args, "symbol_name");
    if repo_name.is_empty() || file_path.is_empty() || symbol_name.is_empty() {
        return error_result("Missing required arguments");
    }
    let Some(db) = state.db() else {
        return error_result("Blast radius analysis failed: database not connected");
    };
    match ibis_search::graph::analyze_blast_radius(&db, &repo_name, &file_path, &symbol_name).await
    {
        Ok(res) => json_result(&res),
        Err(e) => error_result(format!("Blast radius analysis failed: {e}")),
    }
}

/// Scenario: find_dead_code
async fn find_dead_code(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
) -> ToolResult {
    let repo_name = get_string_arg(args, "repo_name");
    if repo_name.is_empty() {
        return error_result("Missing required argument: repo_name");
    }
    let Some(db) = state.db() else {
        return error_result("Dead code analysis failed: database not connected");
    };
    match ibis_search::graph::find_dead_code(&db, &repo_name).await {
        Ok(res) if res.is_empty() => text_result("No dead code found."),
        Ok(res) => text_result(format!(
            "Found {} potentially dead symbols:\n- {}",
            res.len(),
            res.join("\n- ")
        )),
        Err(e) => error_result(format!("Dead code analysis failed: {e}")),
    }
}

/// `logDegradedClaimRead (PR #34): the server-side
/// observability line for clone-only degraded reads that served claims.
/// Zero-claim reads stay silent.
pub fn log_degraded_claim_read(tool: &str, project: &str, detail: &str, claims_served: usize) {
    if claims_served == 0 {
        return;
    }
    tracing::info!(
        "[degraded] {tool} served {claims_served} claim(s) from .ibis/claims/ without SurrealDB (project={project}{detail})"
    );
}

#[cfg(test)]
mod tests {
    use super::transcript_workspace_root;

    #[test]
    fn workspace_root_reads_the_injected_jsonl_record() {
        let transcript = "{\"type\":\"session\",\"id\":\"s\"}\n\
{\"type\":\"repo\",\"state\":{\"available\":true,\"root\":\"C:\\\\devsrc\\\\ibis-assistant\",\"branch\":\"main\"}}\n";
        assert_eq!(
            transcript_workspace_root(transcript).as_deref(),
            Some("C:\\devsrc\\ibis-assistant")
        );
    }

    #[test]
    fn workspace_root_reads_the_opencode_top_level_key() {
        let transcript = r#"{"info":{"id":"s"},"messages":[],"ibis_repo_state":{"available":true,"root":"C:\\devsrc\\rpt-studio"}}"#;
        assert_eq!(
            transcript_workspace_root(transcript).as_deref(),
            Some("C:\\devsrc\\rpt-studio")
        );
    }

    #[test]
    fn workspace_root_is_none_without_a_snapshot() {
        assert!(transcript_workspace_root("{\"type\":\"session\"}\n").is_none());
    }
}
