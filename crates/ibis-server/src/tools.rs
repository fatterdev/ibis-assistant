//! Tool dispatch + project/ingest/credential/settings/log handlers — the
//! AddTool closures (init_project through
//! analyze_logs). Memory/search tools live in [`crate::tools_memory`];
//! ticketing/repo-PR tools in [`crate::tools_ticket`].

use std::sync::Arc;

use ibis_ai::SamplingTransport;
use ibis_db::ids::record_id_to_plain;
use ibis_db::value::Value as DbValue;
use ibis_optimization::tasks::AgentRunParams;
use rmcp::model::{CallToolResult, ContentBlock, Resource};
use rmcp::service::RequestContext;
use rmcp::RoleServer;
use serde_json::{json, Value};

use crate::args::{bool_arg, get_string_arg, str_arg};
use crate::progress::{report, ProgressReporter};
use crate::state::AppState;
use crate::tasks::{NewTask, TaskBegin, TaskRunOutcome};

/// Tool-handler outcome: text or error
/// (`NewToolResultError — isError=true, caller-visible).
pub type ToolResult = Result<CallToolResult, rmcp::ErrorData>;

pub fn text_result(text: impl Into<String>) -> ToolResult {
    Ok(CallToolResult::success(vec![ContentBlock::text(
        text.into(),
    )]))
}

pub fn error_result(message: impl Into<String>) -> ToolResult {
    Ok(CallToolResult::error(vec![ContentBlock::text(
        message.into(),
    )]))
}

pub fn json_result<T: serde::Serialize>(value: &T) -> ToolResult {
    match serde_json::to_string_pretty(value) {
        Ok(text) => text_result(text),
        Err(e) => error_result(format!("JSON marshal failed: {e}")),
    }
}

/// F0.7 — attaches `_meta.ui.resourceUri` (the Memory Curator MCP App) to a
/// successful tool result. Error results keep their plain shape: the UI
/// renders only meaningful executions, and in both cases the textual content
/// stays the guaranteed degradation path for hosts without MCP Apps support.
pub fn with_ui_meta(result: ToolResult) -> ToolResult {
    match result {
        Ok(mut ctr) if !ctr.is_error.unwrap_or(false) => {
            ctr = ctr.with_meta(Some(ibis_httpserver::curator::ui_link_meta()));
            Ok(ctr)
        }
        other => other,
    }
}

/// The request identity (`httpserver.ResolveActor(ctx, …) plumbing):
/// credentials ride the HTTP request extensions; stdio callers are local.
pub fn actor_context(ctx: &RequestContext<RoleServer>) -> ibis_search::ActorContext {
    let creds = ctx
        .extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<ibis_core::auth::Credentials>());
    ibis_search::ActorContext {
        actor: creds.and_then(|c| c.actor.clone()),
        remote_untrusted: creds.map(|c| c.remote_untrusted).unwrap_or(false),
    }
}

/// The HTTP-injected ticketing auth ( context values from the auth
/// middleware headers; explicit fallbacks stay empty).
pub fn ticket_auth(ctx: &RequestContext<RoleServer>) -> ibis_ticketing::AuthContext {
    let creds = ctx
        .extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<ibis_core::auth::Credentials>());
    ibis_ticketing::AuthContext {
        redmine_api_key: creds
            .and_then(|c| c.redmine_key.clone())
            .unwrap_or_default(),
        jira_email: creds.and_then(|c| c.jira_email.clone()).unwrap_or_default(),
        jira_api_token: creds
            .and_then(|c| c.jira_api_token.clone())
            .unwrap_or_default(),
        azure_devops_pat: creds
            .and_then(|c| c.azure_devops_pat.clone())
            .unwrap_or_default(),
    }
}

/// The HTTP-injected repopr auth.
pub fn repopr_auth(ctx: &RequestContext<RoleServer>) -> ibis_repopr::AuthContext {
    let creds = ctx
        .extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<ibis_core::auth::Credentials>());
    ibis_repopr::AuthContext {
        azure_devops_pat: creds
            .and_then(|c| c.azure_devops_pat.clone())
            .unwrap_or_default(),
    }
}

/// The request git token (`auth.GitTokenContextKey — E-A15 made it an
/// explicit `sync_workspace` parameter).
pub fn request_git_token(ctx: &RequestContext<RoleServer>) -> Option<String> {
    ctx.extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<ibis_core::auth::Credentials>())
        .and_then(|c| c.git_token.clone())
        .filter(|t| !t.trim().is_empty())
}

/// Central dispatch (D3): routes a tool name to its handler.
pub async fn dispatch(
    name: &str,
    args: serde_json::Map<String, Value>,
    ctx: rmcp::handler::server::tool::ToolCallContext<'_, crate::mcp_server::IbisServer>,
) -> ToolResult {
    let state = ctx.service.state.clone();
    // WQ-12 T2.4: resolve a deprecated rename alias once, before progress and
    // dispatch, so the old name reaches the canonical handler.
    let name = crate::registry::resolve_tool_alias(name);
    // F0.5: the session peer feeds the `mcp_sampling` reasoning leg — the
    // in-flight request's client answers `sampling/createMessage` for the
    // reasoning lanes reached from this tool call.
    state.sampling.attach(&ctx.request_context.peer);
    let actor = actor_context(&ctx.request_context);
    let session_id = ctx.service.session_id().to_string();
    let client_hint = ctx
        .request_context
        .extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| parts.headers.get("user-agent"))
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    // WQ-15: the initialized session id and the client label are the Activity
    // Operations filter keys. Both are content-free.
    let client_name = crate::mcp_clients::global()
        .identity(&session_id)
        .map(|(_, name)| name)
        .filter(|name| !name.trim().is_empty() && name != "rmcp")
        .or_else(|| client_hint.clone());
    // WQ-15: every tool call becomes a content-free activity event. The
    // project key and actor are the only context captured; args/content never
    // enter the bus.
    let project = args
        .get("project_name")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.is_empty());
    let review_list = name == "memory_review"
        && matches!(
            args.get("action").and_then(Value::as_str),
            None | Some("") | Some("list")
        );
    let activity_id = if crate::activity::tool_is_relevant(name) && !review_list {
        let project_label = crate::activity::safe_project(project.as_deref());
        Some(crate::activity::global().begin(
            "tool",
            match &project_label {
                Some(project) => format!("{name} · {project}"),
                None => name.to_string(),
            },
            Some(name),
            actor.actor.as_deref(),
            project.as_deref(),
            Some(session_id.as_str()),
            client_name.as_deref(),
        ))
    } else {
        None
    };
    let progress = if crate::progress::tool_emits_progress(name) {
        ProgressReporter::attach(&ctx.request_context, activity_id.clone())
    } else {
        None
    };
    crate::telemetry::record_tool_actor(actor.actor.as_deref());
    tracing::info!("MCP Tool Call: {name}");
    let result = match name {
        "init_project" => init_project(&state, &args, progress, ctx).await,
        "update_project_status" => update_project_status(&state, &args).await,
        "sync_local_patch" => sync_local_patch(&state, &args, ctx).await,
        "git_configure_credentials" => git_configure_credentials(&state, &args).await,
        "ingest_code" => ingest_code(&state, &args, progress).await,
        "analyze_logs" => analyze_logs(&state, &args, progress).await,
        "settings_get" => settings_get(&state).await,
        "settings_apply" => settings_apply(&state, &args).await,
        "settings_open_ui" => settings_open_ui(&state).await,
        "agent_run" => agent_run(&state, &args, &actor).await,
        "optimize_knowledge" => optimize_knowledge(&state, &args).await,
        "ticket_get_capabilities" => crate::tools_ticket::ticket_get_capabilities(&state).await,
        "ticket_search" => {
            crate::tools_ticket::ticket_search(&state, &args, &ticket_auth(&ctx.request_context))
                .await
        }
        "ticket_search_my" => {
            crate::tools_ticket::ticket_search_my(&state, &args, &ticket_auth(&ctx.request_context))
                .await
        }
        "ticket_get" => {
            crate::tools_ticket::ticket_get(&state, &args, &ticket_auth(&ctx.request_context)).await
        }
        "ticket_create" => {
            crate::tools_ticket::ticket_create(&state, &args, &ticket_auth(&ctx.request_context))
                .await
        }
        "ticket_update" => {
            crate::tools_ticket::ticket_update(&state, &args, &ticket_auth(&ctx.request_context))
                .await
        }
        "ticket_add_comment" => {
            crate::tools_ticket::ticket_add_comment(
                &state,
                &args,
                &ticket_auth(&ctx.request_context),
            )
            .await
        }
        "ticket_assign" => {
            crate::tools_ticket::ticket_assign(&state, &args, &ticket_auth(&ctx.request_context))
                .await
        }
        "ticket_transition" => {
            crate::tools_ticket::ticket_transition(
                &state,
                &args,
                &ticket_auth(&ctx.request_context),
            )
            .await
        }
        "ticket_list_statuses" => {
            crate::tools_ticket::ticket_list_statuses(
                &state,
                &args,
                &ticket_auth(&ctx.request_context),
            )
            .await
        }
        "ticket_search_users" => {
            crate::tools_ticket::ticket_search_users(
                &state,
                &args,
                &ticket_auth(&ctx.request_context),
            )
            .await
        }
        "ticket_list_projects" => {
            crate::tools_ticket::ticket_list_projects(
                &state,
                &args,
                &ticket_auth(&ctx.request_context),
            )
            .await
        }
        "ticket_mark_resolved" => {
            crate::tools_ticket::ticket_mark_resolved(
                &state,
                &args,
                &ticket_auth(&ctx.request_context),
            )
            .await
        }
        "ticket_mark_closed" => {
            crate::tools_ticket::ticket_mark_closed(
                &state,
                &args,
                &ticket_auth(&ctx.request_context),
            )
            .await
        }
        "ticket_reopen" => {
            crate::tools_ticket::ticket_reopen(&state, &args, &ticket_auth(&ctx.request_context))
                .await
        }
        "repo_pr_create" => {
            crate::tools_ticket::repo_pr_create(&state, &args, &repopr_auth(&ctx.request_context))
                .await
        }
        "repo_pr_complete" => {
            crate::tools_ticket::repo_pr_complete(&state, &args, &repopr_auth(&ctx.request_context))
                .await
        }
        "system_status" => crate::health::surface::system_status(&state, &args).await,
        _ => crate::tools_memory::dispatch(name, args, &state, &actor).await,
    };
    let failed = match &result {
        Ok(output) => output.is_error.unwrap_or(false),
        Err(_) => true,
    };
    let error = match &result {
        Err(err) => Some(err.message.to_string()),
        Ok(output) if output.is_error.unwrap_or(false) => output.content.iter().find_map(|block| {
            if let ContentBlock::Text(text) = block {
                Some(text.text.clone())
            } else {
                None
            }
        }),
        Ok(_) => None,
    };
    crate::mcp_clients::global().record(
        &session_id,
        actor.actor.as_deref(),
        name,
        failed,
        client_hint.as_deref(),
    );
    if let Some(activity_id) = &activity_id {
        if !failed && tool_returns_memory_id(name) {
            if let Some(memory_id) = result_memory_id(&result) {
                crate::activity::global().attach_memory(activity_id, &memory_id);
            }
        }
        crate::activity::global().finish(
            activity_id,
            if failed { "error" } else { "ok" },
            error.as_deref(),
        );
    }
    result
}

/// Tools whose successful result carries the memory id under `id` (or
/// `memory.id`). The activity card uses it for Open/Edit/Archive actions.
fn tool_returns_memory_id(name: &str) -> bool {
    matches!(
        name,
        "memory_add"
            | "memory_update"
            | "set_working_state"
            | "capture_observation"
            | "capture_session_delta"
            | "store_rule"
            | "ingest_design_note"
            | "provide_collaborative_memory"
            | "save_reasoning_outcome"
            | "memory_share"
            | "memory_promote"
    )
}

/// Best-effort extraction of a memory id from a successful tool result.
fn result_memory_id(result: &ToolResult) -> Option<String> {
    let output = result.as_ref().ok()?;
    if output.is_error.unwrap_or(false) {
        return None;
    }
    let text = output.content.iter().find_map(|block| {
        if let ContentBlock::Text(text) = block {
            Some(text.text.as_str())
        } else {
            None
        }
    })?;
    let value: Value = serde_json::from_str(text).ok()?;
    value
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("memory")
                .and_then(|memory| memory.get("id"))
                .and_then(Value::as_str)
        })
        .map(str::to_string)
}

/// Scenario: init_project handler with the F-006 2/3 checkpoint.
async fn init_project(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    progress: Option<ProgressReporter>,
    ctx: rmcp::handler::server::tool::ToolCallContext<'_, crate::mcp_server::IbisServer>,
) -> ToolResult {
    let project_name = get_string_arg(args, "project_name");
    // WQ-13 B1: keep the sighting key for the workspace/ticket lanes. The
    // assigned `repo:<ulid>` is resolved by the memory write path; passing it
    // as the workspace name would change the sync/ticket semantics (B6 moves
    // the ingest lanes to the assigned id explicitly).
    let project_key = state.config().project_key(&project_name);
    // WQ-13 B6: the ingest lanes write the assigned repo id; the workspace
    // and ticket lanes keep the display key.
    let repo_id =
        ibis_db::ids::canonical_repo_ref(&state.project_key(&project_name)).unwrap_or_default();
    let job = ibis_ingest_dynamic::IngestionJob {
        project_name: project_key,
        repo_id: repo_id.clone(),
        origin_url: get_string_arg(args, "origin_url"),
        branch: get_string_arg(args, "branch"),
        commit: get_string_arg(args, "commit"),
        on_sync_done: None,
        on_complete: None,
    };
    state.set_session(crate::state::RepoSession {
        project_name: project_name.clone(),
        origin_url: job.origin_url.clone(),
        branch: job.branch.clone(),
        commit: job.commit.clone(),
    });

    let db = state.db();
    if let Some(db) = &db {
        if !job.project_name.is_empty() {
            // Scenario: the original built this with EscapeSQL; this crate binds (F-002) and uses
            // the D17 UPSERT for the baseline first-write.
            let project_id = ibis_db::ids::format_record_id(
                "project",
                &ibis_db::ids::sanitize_id(&job.project_name),
            );
            let (source, anchor) = if job.commit.is_empty() && !job.branch.is_empty() {
                ("session_branch", job.branch.as_str())
            } else {
                ("session", "")
            };
            let mut vars = ibis_db::executor::Vars::new();
            vars.insert("name".into(), DbValue::from_t(job.project_name.as_str()));
            vars.insert(
                "baseline_commit".into(),
                DbValue::from_t(job.commit.as_str()),
            );
            vars.insert("baseline_branch".into(), DbValue::from_t(anchor));
            vars.insert("baseline_source".into(), DbValue::from_t(source));
            if let Err(err) = db
                .smart_query(
                    &format!(
                        "UPSERT {project_id} SET name = $name, baseline_commit = $baseline_commit, baseline_branch = $baseline_branch, baseline_source = $baseline_source;"
                    ),
                    vars,
                )
                .await
            {
                tracing::warn!("project baseline persist failed: {err}");
            }
        }
    }

    report(&progress, 0, 3, "Syncing git workspace");
    let cfg = state.config();
    let repo_sync = ibis_ingest_dynamic::workspace::sync_workspace(
        &cfg,
        db.clone(),
        request_git_token(&ctx.request_context).as_deref(),
        &job.project_name,
        &job.origin_url,
        &job.branch,
        &job.commit,
    )
    .await;
    let outcome = match repo_sync {
        Ok(outcome) => outcome,
        Err(err) => {
            if let Some((provider, target)) = err.credentials_required_fields() {
                let payload = json!({
                    "status": "credentials_required",
                    "provider": provider,
                    "target": target,
                    "message": err.to_string(),
                });
                return text_result(serde_json::to_string(&payload).unwrap_or_default());
            }
            return error_result(format!("Failed to sync: {err}"));
        }
    };

    if let Some(db) = &db {
        if !project_name.is_empty() && !outcome.actual_commit.is_empty() {
            let project_id = ibis_db::ids::format_record_id(
                "project",
                &ibis_db::ids::sanitize_id(&project_name),
            );
            let mut vars = ibis_db::executor::Vars::new();
            vars.insert(
                "baseline_commit".into(),
                DbValue::from_t(outcome.actual_commit.as_str()),
            );
            vars.insert(
                "baseline_branch".into(),
                DbValue::from_t(job.branch.as_str()),
            );
            if let Err(err) = db
                .smart_query(
                    &format!(
                        "UPDATE {project_id} SET baseline_commit = $baseline_commit, baseline_branch = $baseline_branch, baseline_source = 'init_project';"
                    ),
                    vars,
                )
                .await
            {
                tracing::warn!("project baseline update failed: {err}");
            }
            state.set_session(crate::state::RepoSession {
                project_name: project_name.clone(),
                origin_url: job.origin_url.clone(),
                branch: job.branch.clone(),
                commit: outcome.actual_commit.clone(),
            });
        }
    }
    if !outcome.is_aligned {
        return text_result(format!(
            "{{\"status\": \"requires_patch\", \"closest_known_commit\": \"{}\", \"message\": \"Commit not found on remote. Please use sync_local_patch for perfect alignment or continue with the closest commit.\"}}",
            outcome.actual_commit
        ));
    }

    // 1/3 → git ingest → 2/3 (F-006) → code ingest → 3/3.
    report(&progress, 1, 3, "Ingesting git history and code");
    let Some(db) = db else {
        return error_result("Ingestion failed: database not connected");
    };
    let repo_path = outcome.repo_path.clone();
    // The basename is the display label and the readable symbol/log slug;
    // the record id is the assigned one resolved above (WQ-13 B6).
    let repo_label = crate::assembly::basename_string(&outcome.repo_path);
    let repo_label = if repo_label.is_empty() {
        outcome.repo_path.clone()
    } else {
        repo_label
    };
    let patterns = state.ticket.reference_patterns_for_project(&repo_label);
    let mut pattern_refs: Vec<&str> = Vec::with_capacity(patterns.len());
    for p in &patterns {
        pattern_refs.push(p.as_str());
    }
    if let Err(err) = ibis_ingest_git::ingest_repo(
        db.clone(),
        Some(state.ticket.clone()),
        &repo_path,
        &repo_id,
        &repo_label,
        cfg.redmine_concurrency.max(1) as usize,
        &pattern_refs,
    )
    .await
    {
        return error_result(format!(
            "Ingestion failed: git ingestion error for {repo_label}: {err}"
        ));
    }
    report(&progress, 2, 3, "Indexing AST chunks");
    if let Err(err) = ibis_ingest_code::ingest_codebase(
        db.clone(),
        Arc::new(ibis_ingest_code::AiClientAdapter(state.ai())),
        &repo_path,
        &repo_id,
        &repo_label,
        Some(&cfg),
        None,
    )
    .await
    {
        return error_result(format!(
            "Ingestion failed: code ingestion error for {repo_label}: {err}"
        ));
    }
    crate::assembly::refresh_stale_after_ingest(&db, &state.search(), &repo_path, &repo_id).await;
    report(&progress, 3, 3, "Project ready");
    text_result(format!(
        "{{\"status\": \"aligned\", \"actual_commit\": \"{}\", \"message\": \"Workspace synced and ingestion completed\"}}",
        outcome.actual_commit
    ))
}

/// Scenario: update_project_status : fire-and-forget enqueue.
async fn update_project_status(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
) -> ToolResult {
    let project_name = get_string_arg(args, "project_name");
    let job = ibis_ingest_dynamic::IngestionJob {
        // WQ-13 B1/B6: the workspace/ticket lane keeps the sighting key (see
        // `init_project`); the ingest lanes write the assigned repo id.
        project_name: state.config().project_key(&project_name),
        repo_id: ibis_db::ids::canonical_repo_ref(&state.project_key(&project_name))
            .unwrap_or_default(),
        origin_url: get_string_arg(args, "origin_url"),
        branch: get_string_arg(args, "branch"),
        commit: get_string_arg(args, "commit"),
        on_sync_done: None,
        on_complete: None,
    };
    state.set_session(crate::state::RepoSession {
        project_name: project_name.clone(),
        origin_url: job.origin_url.clone(),
        branch: job.branch.clone(),
        commit: job.commit.clone(),
    });
    state.ingestion.enqueue(job);
    text_result("Update queued successfully.")
}

/// Scenario: sync_local_patch
async fn sync_local_patch(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    ctx: rmcp::handler::server::tool::ToolCallContext<'_, crate::mcp_server::IbisServer>,
) -> ToolResult {
    let _ = ctx;
    let project_name = get_string_arg(args, "project_name");
    let mut patch_text = get_string_arg(args, "patch");
    let commit = get_string_arg(args, "commit");
    if project_name.is_empty() || patch_text.is_empty() {
        return error_result("project_name and patch are required");
    }
    if project_name.contains("..") || project_name.contains(['/', '\\']) {
        return error_result("invalid project_name");
    }
    patch_text = patch_text.replace("\r\n", "\n");
    if !patch_text.ends_with('\n') {
        patch_text.push('\n');
    }

    let cfg = state.config();
    let resolved = match ibis_core::workspace::resolve(&cfg, &project_name) {
        Ok(r) => r,
        Err(err) => {
            return error_result(format!(
                "workspace not found for project {project_name:?}; run init_project first ({err})"
            ));
        }
    };
    if !resolved.owned {
        return text_result(
            json!({
                "status": "live_tree",
                "project_name": project_name,
                "workspace": resolved.path,
                "message": "Live working tree does not need a patch; dirty files are already visible to ingest.",
            })
            .to_string(),
        );
    }
    let repo_path = resolved.path.clone();
    match std::fs::metadata(&repo_path) {
        Ok(meta) if meta.is_dir() => {}
        _ => {
            return error_result(format!(
                "workspace not found for project {project_name:?}; run init_project first"
            ));
        }
    }

    let patch_path = std::path::Path::new(&repo_path).join("ibis-local.patch");
    if let Err(err) = std::fs::write(&patch_path, patch_text.as_bytes()) {
        return error_result(format!("failed to write patch: {err}"));
    }
    // Windows git compatibility: relative patch path ( used
    // "ibis-local.patch" with cmd.Dir = repoPath).
    let runner = ibis_git::GitRunner::anonymous();
    let apply_outcome = match runner
        .run(
            &repo_path,
            &["apply", "--whitespace=nowarn", "ibis-local.patch"],
        )
        .await
    {
        Ok(out) => Ok(out),
        Err(first_err) => {
            match runner
                .run(
                    &repo_path,
                    &["apply", "--3way", "--whitespace=nowarn", "ibis-local.patch"],
                )
                .await
            {
                Ok(out) => Ok(out),
                Err(second_err) => {
                    // Keep the failed patch for diagnosis.
                    let _ = std::fs::write(
                        std::path::Path::new(&repo_path).join("ibis-local.failed.patch"),
                        patch_text.as_bytes(),
                    );
                    Err(format!(
                        "git apply failed: {first_err}; retry: {second_err}"
                    ))
                }
            }
        }
    };
    if let Err(message) = apply_outcome {
        let _ = std::fs::remove_file(&patch_path);
        return error_result(message);
    }
    let _ = std::fs::remove_file(&patch_path);

    match state.get_session(&project_name) {
        Some(mut sess) => {
            if !commit.is_empty() {
                sess.commit = commit.clone();
            }
            state.set_session(sess);
        }
        None => {
            state.set_session(crate::state::RepoSession {
                project_name: project_name.clone(),
                commit: commit.clone(),
                ..Default::default()
            });
        }
    }

    let db = state.db();
    let reingest = db.is_some() && state.ai().is_embedding_functional();
    if reingest {
        // WQ-13 B6: the code graph writes the assigned repo id; the label is
        // the display/slug only.
        let repo_id =
            ibis_db::ids::canonical_repo_ref(&state.project_key(&project_name)).unwrap_or_default();
        if let Err(err) = ibis_ingest_code::ingest_codebase(
            db.clone().expect("checked above"),
            Arc::new(ibis_ingest_code::AiClientAdapter(state.ai())),
            &repo_path,
            &repo_id,
            &project_name,
            Some(&cfg),
            None,
        )
        .await
        {
            tracing::warn!("sync_local_patch: ingest after patch failed: {err}");
        } else {
            crate::assembly::refresh_stale_after_ingest(
                db.as_ref().expect("checked above"),
                &state.search(),
                &repo_path,
                &project_name,
            )
            .await;
        }
    }

    let head = runner
        .run(&repo_path, &["rev-parse", "HEAD"])
        .await
        .ok()
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
        .unwrap_or_default();
    text_result(format!(
        "{{\"status\":\"patched\",\"project_name\":\"{project_name}\",\"workspace_commit\":\"{head}\",\"requested_commit\":\"{commit}\",\"message\":\"Local patch applied and workspace re-indexed\"}}"
    ))
}

/// Scenario: git_configure_credentials
async fn git_configure_credentials(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
) -> ToolResult {
    let target = get_string_arg(args, "target");
    let provider = get_string_arg(args, "provider");
    let auth_type_str = get_string_arg(args, "auth_type");
    let token = get_string_arg(args, "token");
    let username = get_string_arg(args, "username");
    let ssh_key = get_string_arg(args, "ssh_private_key");

    if target.is_empty() {
        return error_result("Argument 'target' is required");
    }
    if auth_type_str.is_empty() {
        return error_result("Argument 'auth_type' is required");
    }
    let auth_type = match auth_type_str.to_lowercase().as_str() {
        "token" => {
            if token.is_empty() {
                return error_result("Argument 'token' is required for token auth");
            }
            ibis_git::AuthType::token()
        }
        "basic" => {
            if token.is_empty() {
                return error_result("Argument 'token' is required for basic auth (as password)");
            }
            ibis_git::AuthType::basic()
        }
        "ssh" => {
            if ssh_key.is_empty() {
                return error_result("Argument 'ssh_private_key' is required for ssh auth");
            }
            ibis_git::AuthType::ssh()
        }
        _ => return error_result("Invalid auth_type, must be: token, basic, or ssh"),
    };

    let cred = ibis_git::Credential {
        target,
        provider,
        auth_type,
        token,
        username,
        ssh_private_key: ssh_key,
    };
    let db = state.db();
    if db.is_none() {
        return error_result("Failed to save credentials: database client not initialized");
    }
    let store = credential_store(db.expect("checked above"));
    if let Err(err) = store.save_credential(&cred).await {
        return error_result(format!("Failed to save credentials: {err}"));
    }
    text_result("{\"status\": \"configured\", \"message\": \"Git credentials saved successfully\"}")
}

/// The credential store wired to the executor.
pub(crate) fn credential_store(
    db: Arc<dyn ibis_db::executor::Executor>,
) -> ibis_git::CredentialStore {
    ibis_git::CredentialStore::new(Some(
        Arc::new(ibis_ingest_dynamic::ExecutorCredentialDb(db)) as Arc<dyn ibis_git::CredentialDb>,
    ))
}

/// Scenario: ingest_code
async fn ingest_code(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    progress: Option<ProgressReporter>,
) -> ToolResult {
    let Some(db) = state.db() else {
        return error_result("Database not connected");
    };
    // Finding N-A03 : the gate checked the legacy
    // `cfg.GeminiKeys` slice, refusing cloud-only installs configured via
    // `ai.reasoning.clouds.gemini`; this crate gates on the embedding
    // capability itself.
    if !state.ai().is_embedding_functional() {
        return error_result("No AI Keys configured");
    }

    let cfg = state.config();
    let path = get_string_arg(args, "path");
    let targets: Vec<String> = if !path.is_empty() {
        vec![path]
    } else {
        state.active_repos.clone()
    };

    let mut output = String::new();
    for r in targets {
        let repo_label = crate::assembly::basename_string(&r);
        let repo_label = if repo_label.is_empty() {
            r.clone()
        } else {
            repo_label
        };
        // WQ-13 B6: the code graph writes the assigned repo id. An
        // unresolved path is an explicit error, never a name-derived id.
        let Some(repo_id) = ibis_db::ids::canonical_repo_ref(&state.project_key(&repo_label))
        else {
            output.push_str(&format!(
                "Error scanning {r}: repo identity is unresolved; run init_project first\n"
            ));
            continue;
        };
        match ibis_ingest_code::ingest_codebase(
            db.clone(),
            Arc::new(ibis_ingest_code::AiClientAdapter(state.ai())),
            &r,
            &repo_id,
            &repo_label,
            Some(&cfg),
            None,
        )
        .await
        {
            Err(err) => output.push_str(&format!("Error scanning {r}: {err}\n")),
            Ok(()) => {
                report(&progress, 1, 1, &format!("Scanned {repo_label}"));
                crate::assembly::refresh_stale_after_ingest(&db, &state.search(), &r, &repo_id)
                    .await;
                output.push_str(&format!("Successfully scanned {r}\n"));
            }
        }
    }
    text_result(output)
}

/// Scenario: analyze_logs . Path components are sanitized at the
/// tool boundary (M-A04-class traversal defense, finding N-A04).
async fn analyze_logs(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    progress: Option<ProgressReporter>,
) -> ToolResult {
    let project_name = get_string_arg(args, "project_name");
    let mut log_file = get_string_arg(args, "log_file");
    let log_text = get_string_arg(args, "log_text");
    if project_name.is_empty() {
        return error_result("project_name is required");
    }
    if log_text.is_empty() {
        return error_result("log_text is required");
    }
    if log_file.is_empty() {
        log_file = "mcp_tool.log".to_string();
    }
    let clean_lines: Vec<String> = log_text
        .split('\n')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    if clean_lines.is_empty() {
        return text_result("[]");
    }
    let cfg = state.config();
    let path = std::path::Path::new(cfg.logs_root.trim())
        .join(sanitize_component(&project_name))
        .join(sanitize_component(&log_file))
        .display()
        .to_string();
    let mut analyzer = ibis_ingest_logs::LogAnalyzer::new_with_project(
        &path,
        &project_name,
        Some(cfg.clone()),
        state.db(),
        Some(state.ai()),
    )
    .await;
    // WQ-13 B6: the anomaly's source_file link uses the assigned repo id.
    analyzer.repo_id =
        ibis_db::ids::canonical_repo_ref(&state.project_key(&project_name)).unwrap_or_default();
    analyzer.progress =
        progress.map(|p| Arc::new(p) as Arc<dyn ibis_ingest_logs::ProgressReporter>);
    let (anomalies, err) = analyzer.process_batch_sync(&clean_lines).await;
    if let Some(err) = err {
        return error_result(format!("Analysis failed: {err}"));
    }
    if !anomalies.is_empty() {
        let mut max_severity = 0i64;
        let mut sb = String::new();
        sb.push_str(&format!(
            "MCP Synchronous Log Report for Project: {project_name} (File: {log_file})\r\n\r\n"
        ));
        sb.push_str(&format!(
            "Detected {} errors/anomalies:\r\n\r\n",
            anomalies.len()
        ));
        for e in &anomalies {
            if e.severity > max_severity {
                max_severity = e.severity;
            }
            sb.push_str(&format!("Category: {}\r\n", e.category));
            sb.push_str(&format!("Severity: {}/10\r\n", e.severity));
            if !e.file.is_empty() {
                sb.push_str(&format!("File: {}\r\n", e.file));
            }
            if !e.cause.is_empty() {
                sb.push_str(&format!("Cause: {}\r\n", e.cause));
            }
            sb.push_str("Stack Trace:\r\n");
            sb.push_str(&format!("{}\r\n\r\n", e.stack_trace));
        }
        let notifier = ibis_ingest_logs::Notifier::new(cfg, state.db());
        // Scenario: discarded the queue error (`notifier.QueueNotification(...)`);
        // this crate logs it at warn (N-A05).
        if let Err(err) = notifier
            .queue_notification(&project_name, &log_file, anomalies.len(), max_severity, &sb)
            .await
        {
            tracing::warn!("analyze_logs: notification queueing failed: {err}");
        }
    }
    json_result(&anomalies)
}

/// Path-component sanitizer (M-A04 pattern) for MCP-tool-supplied names.
fn sanitize_component(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | ':' => '_',
            other => other,
        })
        .collect();
    if sanitized == ".." || sanitized == "." {
        "_".to_string()
    } else {
        sanitized
    }
}

/// Scenario: settings_get
async fn settings_get(state: &Arc<AppState>) -> ToolResult {
    let cfg = state.config();
    let probe = ibis_settings::probe(&cfg.ai.embedding.url).await;
    let rec = ibis_settings::recommend(&cfg, &probe);
    let store_dimension = match state.db() {
        Some(db) => ibis_db::schema::read_store_dimension(db.as_ref())
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let onboarding = ibis_settings::onboarding(&cfg, probe.ollama_reachable, store_dimension).await;
    let migration = ibis_settings::migration_preview(&cfg);
    let diagnostics = ibis_settings::diagnostics(&cfg);
    let endpoints = onboarding.endpoints.clone();
    let agent_backends = onboarding.agents.clone();
    // F0.5: the effective provider reflects the plugin-mode default
    // (`ide_sampling`) and the live sampling availability.
    let provider = {
        let raw = cfg.ai.reasoning.provider.trim().to_lowercase();
        if (raw.is_empty() || raw == "hybrid") && cfg.is_plugin() {
            "ide_sampling".to_string()
        } else {
            raw
        }
    };
    let out = json!({
        "probe": probe,
        "summary": rec.summary,
        "fields": rec.fields,
        "settings_url": ibis_settings::open_url(&cfg.public_base_url()),
        "provider": provider,
        "sampling_available": state.sampling.connected(),
        "cloud_primary": cfg.ai.reasoning.resolve_cloud_primary(),
        // WQ-8: registry/onboarding/migration/diagnostics surfaces.
        "endpoints": endpoints,
        "agent_backends": agent_backends,
        "onboarding": onboarding,
        "migration": migration,
        "diagnostics": diagnostics,
    });
    json_result(&out)
}

/// Parses the WQ-8 patch sections from the tool arguments (unknown/malformed
/// sections are rejected with an actionable message).
fn settings_patch_from_args(
    args: &serde_json::Map<String, Value>,
) -> Result<ibis_settings::ApplyPatch, String> {
    let mut patch = ibis_settings::ApplyPatch::default();
    if let Some(value) = args.get("endpoints") {
        patch.endpoints = Some(
            serde_json::from_value(value.clone())
                .map_err(|err| format!("invalid endpoints patch: {err}"))?,
        );
    }
    if let Some(value) = args.get("agent_backends") {
        patch.agent_backends = Some(
            serde_json::from_value(value.clone())
                .map_err(|err| format!("invalid agent_backends patch: {err}"))?,
        );
    }
    if let Some(value) = args.get("defaults") {
        patch.defaults = Some(
            serde_json::from_value(value.clone())
                .map_err(|err| format!("invalid defaults patch: {err}"))?,
        );
    }
    if let Some(value) = args.get("embedding") {
        patch.embedding = Some(
            serde_json::from_value(value.clone())
                .map_err(|err| format!("invalid embedding patch: {err}"))?,
        );
    }
    Ok(patch)
}

/// Scenario: settings_apply . The applied config swaps the
/// state snapshot (`*cfg = *out — race, N-A01).
async fn settings_apply(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
) -> ToolResult {
    let mut choices = ibis_settings::UserChoices {
        ai_mode: str_arg(args, "ai_mode"),
        gemini_key: str_arg(args, "gemini_key"),
        openai_key: str_arg(args, "openai_key"),
        claude_key: str_arg(args, "claude_key"),
        always_smallest_local: bool_arg(args, "always_smallest_local"),
        use_cloud_when_no_gpu: Some(bool_arg(args, "use_cloud_when_no_gpu")),
        ..Default::default()
    };
    if let Some(v) = args.get("use_ide_provided_models").and_then(Value::as_bool) {
        choices.use_ide_provided_models = Some(v);
    }
    let cfg = state.config();
    let patch = match settings_patch_from_args(args) {
        Ok(patch) => patch,
        Err(message) => return error_result(message),
    };
    let (out, diff) = if patch.is_empty() {
        // Scenario: passed a probe that Apply ignored (K-A07); this crate
        // drops the dead parameter. `apply` is infallible (K-A07).
        ibis_settings::apply(&cfg, &choices)
    } else {
        // WQ-8: patch keys alongside the legacy fields; the legacy AI fields
        // are translated into the same patch.
        let mut base = ibis_settings::engine::apply_runtime_choices(&cfg, &choices);
        if let Some(value) = args.get("use_cloud_when_no_gpu").and_then(Value::as_bool) {
            base.ai.reasoning.routing.use_cloud_when_no_gpu = value;
        }
        if let Some(value) = args.get("use_ide_provided_models").and_then(Value::as_bool) {
            base.ai.reasoning.use_ide_provided_models = value;
        }
        let mut patch = patch;
        let legacy = ibis_settings::patch_from_choices(&base, &choices);
        ibis_settings::merge_patches(&mut patch, legacy);
        match ibis_settings::apply_patch(&base, &patch) {
            Ok(applied) => applied,
            Err(errors) => {
                return json_result(&json!({
                    "ok": false,
                    "errors": errors,
                }))
            }
        }
    };
    let restart = ibis_settings::restart_required(&cfg, &out);
    let path = if cfg.config_path.is_empty() {
        "config.json".to_string()
    } else {
        cfg.config_path.clone()
    };
    let data = match serde_json::to_string_pretty(&out) {
        Ok(d) => d,
        Err(err) => return error_result(err.to_string()),
    };
    if let Err(err) = std::fs::write(&path, data) {
        return error_result(err.to_string());
    }
    *state.cfg.write().unwrap() = out;
    // WQ-8 hot reload: endpoints/agents/defaults swap the AI client in place.
    let mut warnings = Vec::new();
    let mut restart_required = restart;
    if let Err(err) = state.rebuild_ai().await {
        warnings.push(format!(
            "The config was saved, but the live reload failed: {err}. Restart Ibis Assistant to apply it."
        ));
        restart_required = true;
    }
    // F0.6: the config changed — hot-reload the ticketing provider set from
    // `config/ticketing_config.json` and announce `notifications/tools/`
    // `list_changed` when the visibility gate flips.
    crate::assembly::reload_ticketing(state).await;
    json_result(&json!({
        "ok": true,
        "path": path,
        "diff": diff,
        "restart_required": restart_required,
        "warnings": warnings,
    }))
}

/// Scenario: settings_open_ui
async fn settings_open_ui(state: &Arc<AppState>) -> ToolResult {
    let cfg = state.config();
    let search = state.search();
    let memory: Option<Arc<dyn ibis_settings::MemoryService>> =
        Some(Arc::new(ibis_settings::SearchMemoryAdapter(search)));
    let store_dimension = match state.db() {
        Some(db) => ibis_db::schema::read_store_dimension(db.as_ref())
            .await
            .ok()
            .flatten(),
        None => None,
    };
    // WQ-8: the plugin-mode ephemeral server writes through the same config
    // cell and awaits the same rebuild hook.
    let apply_state = state.clone();
    let apply: ibis_settings::ApplyHook = Arc::new(move || {
        let state = apply_state.clone();
        Box::pin(async move {
            state.rebuild_ai().await?;
            crate::assembly::reload_ticketing(&state).await;
            Ok(())
        })
    });
    match ibis_settings::open_settings_url_with_state(
        state.cfg.clone(),
        memory,
        Some(apply),
        store_dimension,
    )
    .await
    {
        Ok(url) => {
            let mut msg = format!("Open Settings UI: {url}");
            if cfg.is_plugin() && url.contains("token=") {
                msg.push_str("\n(Ephemeral loopback listener for plugin mode; token required. Prefer a personal daemon on :3030 if you want a shared runtime.)");
            }
            text_result(msg)
        }
        Err(err) => error_result(format!("settings UI: {err}")),
    }
}

/// `agent_run` arguments. The registry advertises the same shape; the derived
/// `JsonSchema` is the typed contract used to validate incoming JSON.
#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(default)]
struct AgentRunInput {
    backend: String,
    model: String,
    prompt: String,
    cwd: String,
    repository: String,
    permission: String,
    sandbox: bool,
    max_turns: Option<u32>,
    timeout_secs: Option<u64>,
    budget_tokens: Option<u64>,
    fork_from: Option<String>,
}

/// WQ-8 S6: start a delegated agent run as an E16 task. Returns immediately
/// with the task id and the `ibis://tasks/{id}` resource link; the run itself
/// is detached (never tied to the MCP request scope) and cancellable through
/// `tasks/cancel`.
async fn agent_run(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
    actor: &ibis_search::ActorContext,
) -> ToolResult {
    let input: AgentRunInput = match serde_json::from_value(Value::Object(args.clone())) {
        Ok(input) => input,
        Err(err) => {
            return error_result(format!(
                "invalid agent_run arguments: {err}. Expected backend, prompt, cwd/repository, \
                 permission, sandbox, max_turns, timeout_secs, budget_tokens, fork_from"
            ))
        }
    };
    let cfg = state.config();
    let cwd = if input.cwd.trim().is_empty() {
        input.repository.clone()
    } else {
        input.cwd.clone()
    };
    let params = AgentRunParams {
        backend: input.backend,
        model: input.model,
        prompt: input.prompt,
        cwd,
        repository: input.repository,
        permission: input.permission,
        sandbox: input.sandbox,
        max_turns: input.max_turns.unwrap_or(0),
        timeout_secs: input.timeout_secs.unwrap_or(0),
        budget_tokens: input.budget_tokens,
        fork_from: input.fork_from,
    };
    let spec = match crate::agent_run::normalize_agent_params(&cfg, params) {
        Ok(spec) => spec,
        Err(err) => return error_result(format!("agent_run rejected: {err}")),
    };
    let Some(tasks) = state.tasks() else {
        return error_result(
            "agent_run requires the durable task store (database not connected); connect a \
             database or run the personal/server daemon",
        );
    };
    let actor = actor.actor.as_deref().unwrap_or("local");
    let new = match NewTask::agent_run(spec.params.clone(), actor) {
        Ok(new) => new,
        Err(err) => return error_result(format!("agent_run task: {err}")),
    };
    let begin = match tasks.begin(new).await {
        Ok(begin) => begin,
        Err(err) => return error_result(format!("agent_run task store: {err}")),
    };
    match begin {
        TaskBegin::AlreadyRunning {
            task_id,
            status,
            attempts,
        } => agent_run_response(
            &task_id,
            &spec.params,
            if status == "running" {
                "running"
            } else {
                "queued"
            },
            false,
            Some(attempts),
        ),
        TaskBegin::Degraded { reason, .. } => error_result(format!(
            "agent_run requires the durable task store for approvals/usage/checkpointing; the \
             store is unavailable: {reason}"
        )),
        TaskBegin::Claimed(start) => {
            let task_id = record_id_to_plain(&start.row.id);
            let created = start.created;
            let attempts = start.row.claims;
            let registry = crate::agent_run::registry_from_config(&cfg);
            let pass = crate::agent_run::AgentRunPass::new(
                task_id.clone(),
                cfg.clone(),
                registry,
                tasks.approvals(),
                tasks.control(),
            );
            let tasks = tasks.clone();
            let spawned_id = task_id.clone();
            tokio::spawn(async move {
                match tasks.execute_agent(*start, &pass).await {
                    Ok(TaskRunOutcome::Completed { task_id }) => {
                        tracing::info!("Agent run completed ({task_id})");
                    }
                    Ok(TaskRunOutcome::Cancelled { task_id }) => {
                        tracing::info!("Agent run cancelled ({task_id})");
                    }
                    Ok(TaskRunOutcome::Failed { task_id, error }) => {
                        tracing::error!("Agent run failed ({task_id}): {error}");
                    }
                    Ok(outcome) => tracing::info!("Agent run {spawned_id}: {outcome:?}"),
                    Err(err) => tracing::error!("Agent run {spawned_id} failed: {err}"),
                }
            });
            agent_run_response(
                &task_id,
                &spec.params,
                if created { "queued" } else { "resumed" },
                true,
                Some(attempts),
            )
        }
    }
}

fn agent_run_response(
    task_id: &str,
    params: &AgentRunParams,
    status: &str,
    created: bool,
    attempts: Option<i64>,
) -> ToolResult {
    let uri = format!("{}/{}", crate::resources::TASKS_URI, task_id);
    let payload = json!({
        "task_id": task_id,
        "uri": uri,
        "status": status,
        "created": created,
        "attempts": attempts,
        "backend": params.backend,
        "model": params.model,
        "cwd": params.cwd,
        "permission": params.permission,
        "sandbox": params.sandbox,
        "max_turns": params.max_turns,
        "timeout_secs": params.timeout_secs,
        "budget_tokens": params.budget_tokens,
        "fork_from": params.fork_from,
        "cancel": format!("tasks/cancel {task_id}"),
    });
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|err| err.to_string());
    Ok(CallToolResult::success(vec![
        ContentBlock::text(text),
        ContentBlock::resource_link(Resource::new(uri, "Durable Task")),
    ]))
}

/// Scenario: optimize_knowledge : detached via tokio::spawn.
async fn optimize_knowledge(
    state: &Arc<AppState>,
    args: &serde_json::Map<String, Value>,
) -> ToolResult {
    let iter = args
        .get("iterations")
        .and_then(Value::as_f64)
        .map(|v| v as usize)
        .unwrap_or(10);
    // Detach from the request scope: the MCP call returns immediately and
    // the MCP request context would cancel attached work.
    let state = state.clone();
    tokio::spawn(async move {
        let optimizer = ibis_optimization::Optimizer::new(
            state.db(),
            Some(
                Arc::new(crate::state::ClientAIAdapter(state.ai())) as Arc<dyn ibis_ai::AIProvider>
            ),
            Some(state.search()),
        );
        if let Err(err) = optimizer.optimize_loop(iter).await {
            tracing::error!("Optimization failed: {err}");
        } else {
            tracing::info!("Optimization completed for {iter} iterations.");
        }
    });
    text_result(format!("Optimization started for {iter} iterations."))
}

#[cfg(test)]
mod ui_meta_tests {
    use super::*;
    use ibis_httpserver::curator;
    use rmcp::model::ContentBlock;

    /// F0.7 text-fallback gate: a successful memory-tool result keeps its
    /// textual content (hosts without MCP Apps support render this) and
    /// gains `_meta.ui.resourceUri -> ui://ibis/memory-curator`.
    #[test]
    fn successful_results_keep_text_and_gain_the_curator_link() {
        let result = with_ui_meta(text_result("{\"id\":\"memory:1\"}")).expect("ok result");
        assert_eq!(result.is_error, Some(false));
        match result.content.first().expect("text block always present") {
            ContentBlock::Text(text) => assert!(text.text.contains("memory:1")),
            other => panic!("expected text content, got {other:?}"),
        }
        let uri = result
            .meta
            .as_ref()
            .and_then(|meta| meta.get("ui"))
            .and_then(|ui| ui.get("resourceUri"))
            .and_then(|v| v.as_str())
            .expect("ui.resourceUri present");
        assert_eq!(uri, curator::CURATOR_URI);
    }

    /// Error results never carry the UI linkage.
    #[test]
    fn error_results_stay_meta_free() {
        let result = with_ui_meta(error_result("boom")).expect("error is still an ok result");
        assert_eq!(result.is_error, Some(true));
        assert!(result.meta.is_none(), "no _meta on error results");
    }

    /// The wire shape: `_meta.ui.resourceUri` alongside the text block.
    #[test]
    fn wire_shape_carries_the_meta_key() {
        let result = with_ui_meta(text_result("hi")).expect("ok result");
        let wire = serde_json::to_value(&result).expect("result serializes");
        assert_eq!(
            wire["_meta"]["ui"]["resourceUri"],
            serde_json::Value::String(curator::CURATOR_URI.to_string())
        );
        assert_eq!(wire["content"][0]["type"], "text");
        assert_eq!(wire["content"][0]["text"], "hi");
    }

    /// The Memory Curator linkage table covers exactly the three memory
    /// tools the plan names (and nothing else).
    #[test]
    fn curator_linkage_covers_the_three_memory_tools() {
        assert_eq!(
            crate::registry::CURATOR_TOOLS,
            &["memory_add", "memory_search", "memory_expand"]
        );
        for name in crate::registry::CURATOR_TOOLS {
            assert!(
                crate::registry::is_curator_tool(name),
                "{name} is a curator tool"
            );
        }
        assert!(!crate::registry::is_curator_tool("get_rules"));
    }
}

#[cfg(test)]
mod settings_tool_tests {
    use super::*;
    use ibis_ai::Client;
    use ibis_core::config::Config;
    use ibis_search::SearchService;

    async fn fake_state(cfg: Config) -> Arc<AppState> {
        let db: Option<Arc<dyn ibis_db::Executor>> = None;
        let ticket = crate::assembly::assemble_ticketing(db.clone()).await.0;
        let repopr = crate::assembly::assemble_repopr(&ticket.config().clone());
        let cfg = Arc::new(cfg);
        Arc::new(AppState {
            cfg: Arc::new(std::sync::RwLock::new((*cfg).clone())),
            db: Arc::new(std::sync::RwLock::new(db)),
            search: Arc::new(std::sync::RwLock::new(Arc::new(SearchService::new(
                None, None,
            )))),
            ai: Arc::new(std::sync::RwLock::new(Arc::new(Client::new(
                None, None, None,
            )))),
            ticket,
            repopr,
            sessions: std::sync::Mutex::new(std::collections::HashMap::new()),
            repo_ids: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            ingestion: Arc::new(ibis_ingest_dynamic::queue::ProjectIngestionManager::new(
                cfg.clone(),
                None,
            )),
            active_repos: Vec::new(),
            db_process: std::sync::Mutex::new(None),
            resource_subs: crate::resources::ResourceSubscriptions::default(),
            sampling: Arc::new(crate::sampling::SamplingSessionRegistry::new()),
            tasks: std::sync::Mutex::new(None),
            task_shutdown: tokio_util::sync::CancellationToken::new(),
            tool_discovery: crate::tool_discovery::ToolDiscovery::new(false),
        })
    }

    fn tool_text(result: ToolResult) -> String {
        let result = result.expect("tool result");
        match &result.content[0] {
            ContentBlock::Text(text) => text.text.clone(),
            other => panic!("unexpected content block: {other:?}"),
        }
    }

    /// `settings_get` exposes the registry sections; `settings_apply` accepts
    /// the patch keys, writes the config, hot-reloads and reports the diff
    /// instead of the old unconditional restart message.
    #[tokio::test]
    async fn settings_get_and_apply_contract() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        let mut cfg = Config {
            config_path: path.display().to_string(),
            ..Config::default()
        };
        cfg.ai.embedding.url = "http://127.0.0.1:1".into();
        cfg.ai.embedding.provider = "gemini".into();
        cfg.ai.reasoning.provider = "none".into();
        let state = fake_state(cfg).await;

        let text = tool_text(settings_get(&state).await);
        let value: Value = serde_json::from_str(&text).unwrap();
        for key in [
            "endpoints",
            "agent_backends",
            "onboarding",
            "migration",
            "diagnostics",
        ] {
            assert!(value.get(key).is_some(), "settings_get missing {key}");
        }
        assert_eq!(value["agent_backends"].as_array().unwrap().len(), 6);

        let mut args = serde_json::Map::new();
        args.insert(
            "endpoints".to_string(),
            json!({
                "upsert": {
                    "fast": {
                        "kind": "openai_chat",
                        "base_url": "https://api.example/v1",
                        "api_key": "secret-1234",
                        "models": {"chat": "fast-model"}
                    }
                },
                "remove": []
            }),
        );
        args.insert(
            "defaults".to_string(),
            json!({"reasoning_provider": "fast", "cloud_fallback_order": ["fast"]}),
        );
        let text = tool_text(settings_apply(&state, &args).await);
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["ok"], true, "{value}");
        assert_eq!(value["restart_required"], false, "{value}");
        assert!(
            !text.contains("Restart to reload providers"),
            "the unconditional restart message must be gone: {text}"
        );
        let paths: Vec<&str> = value["diff"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"ai.endpoints.fast"), "{paths:?}");

        let live = state.config();
        assert_eq!(live.ai.endpoints["fast"].models.chat, "fast-model");
        assert_eq!(live.ai.reasoning.provider, "fast");
        let written: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.ai.endpoints["fast"].api_key.get(), "secret-1234");
    }

    /// A rejected patch returns the frozen errors and never writes the config.
    #[tokio::test]
    async fn settings_apply_rejects_invalid_patch() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        let mut cfg = Config {
            config_path: path.display().to_string(),
            ..Config::default()
        };
        cfg.ai.embedding.provider = "gemini".into();
        cfg.ai.reasoning.provider = "none".into();
        let state = fake_state(cfg).await;
        let mut args = serde_json::Map::new();
        args.insert(
            "endpoints".to_string(),
            json!({"upsert": {"bad": {"kind": "grpc"}}, "remove": []}),
        );
        let text = tool_text(settings_apply(&state, &args).await);
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["errors"][0]["code"], "invalid_kind");
        assert!(!path.exists(), "a rejected patch must not write the config");
    }

    /// WQ-8 S6: the typed `agent_run` contract (schemars) mirrors the registry
    /// table, and the success result carries the task id + resource link.
    #[test]
    fn agent_run_schema_and_result_shape() {
        let schema = serde_json::to_value(schemars::schema_for!(AgentRunInput)).expect("schema");
        let properties = schema["properties"].as_object().expect("properties");
        for name in [
            "backend",
            "model",
            "prompt",
            "cwd",
            "repository",
            "permission",
            "sandbox",
            "max_turns",
            "timeout_secs",
            "budget_tokens",
            "fork_from",
        ] {
            assert!(properties.contains_key(name), "missing {name}");
        }

        let params = AgentRunParams {
            backend: "opencode".to_string(),
            model: "m".to_string(),
            prompt: "fix".to_string(),
            cwd: "C:/repo".to_string(),
            repository: "repo".to_string(),
            permission: "read_only".to_string(),
            sandbox: false,
            max_turns: 8,
            timeout_secs: 60,
            budget_tokens: Some(1000),
            fork_from: None,
        };
        let result = agent_run_response(
            "task:0123456789abcdef0123456789abcdef",
            &params,
            "queued",
            true,
            Some(1),
        )
        .expect("result");
        assert_eq!(result.content.len(), 2, "text + resource link");
        let text = result.content[0]
            .as_text()
            .expect("text block")
            .text
            .clone();
        let payload: Value = serde_json::from_str(&text).expect("payload json");
        assert_eq!(payload["task_id"], "task:0123456789abcdef0123456789abcdef");
        assert_eq!(
            payload["uri"],
            "ibis://tasks/task:0123456789abcdef0123456789abcdef"
        );
        assert_eq!(payload["permission"], "read_only");
        assert_eq!(payload["sandbox"], false);
        assert_eq!(payload["budget_tokens"], 1000);
        match &result.content[1] {
            ContentBlock::ResourceLink(resource) => {
                assert_eq!(
                    resource.uri,
                    "ibis://tasks/task:0123456789abcdef0123456789abcdef"
                );
                assert_eq!(resource.name, "Durable Task");
            }
            other => panic!("expected a resource link, got {other:?}"),
        }
    }

    #[test]
    fn agent_run_rejects_invalid_arguments_actionably() {
        let value = json!({"backend": "opencode", "prompt": 7});
        let error = serde_json::from_value::<AgentRunInput>(value).expect_err("typed args");
        assert!(error.to_string().contains("invalid type"), "{error}");
    }
}
