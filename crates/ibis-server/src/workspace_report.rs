//! WQ-15 follow-up — read-only workspace repository report.
//!
//! `GET /api/v1/workspace/repos?projects=a,b` answers the Memory view's
//! onboarding question: which repos does the runtime already know, and how
//! much current memory / indexed code do they carry? It is a pure read:
//! no repo row is created, no ingestion is triggered.
//!
//! Response (content-free; names, status and counts only):
//!
//! ```json
//! {
//!   "generated_at": "…",
//!   "repos": [
//!     {
//!       "name": "ibis",
//!       "aliases": ["ibis", "ibis-assistant"],
//!       "repo_id": "repo:…",
//!       "in_ibis": true,
//!       "status": "active",
//!       "memories": 16,
//!       "files": 215
//!     }
//!   ]
//! }
//! ```
//!
//! A requested project with no repo row is echoed with `in_ibis: false` and
//! zero counts so the UI can offer "Initialize / Scan" instead of pretending
//! the repo is absent from the workspace.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use ibis_db::executor::{Executor, Vars};
use ibis_search::rows;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::state::AppState;

#[derive(Clone)]
struct WorkspaceState {
    state: Arc<AppState>,
}

#[derive(Debug, Default, Deserialize)]
struct WorkspaceQuery {
    /// Comma-separated repo labels or aliases (workspace folder names).
    #[serde(default)]
    projects: String,
}

/// `GET /api/v1/workspace/repos` — read-only repo readiness.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/v1/workspace/repos", get(handler))
        .layer(middleware::from_fn(crate::health::http::require_trusted))
        .with_state(WorkspaceState { state })
}

async fn handler(
    State(state): State<WorkspaceState>,
    Query(query): Query<WorkspaceQuery>,
) -> impl IntoResponse {
    let Some(db) = state.state.db() else {
        return Json(json!({
            "generated_at": now_rfc3339(),
            "repos": [],
            "error": "database not connected",
        }));
    };

    let requested: Vec<String> = query
        .projects
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();

    match report(db.as_ref(), &requested).await {
        Ok(repos) => Json(json!({
            "generated_at": now_rfc3339(),
            "repos": repos,
        })),
        Err(error) => Json(json!({
            "generated_at": now_rfc3339(),
            "repos": [],
            "error": error,
        })),
    }
}

#[derive(Debug, Clone)]
struct RepoAggregate {
    id: String,
    name: String,
    status: String,
    aliases: BTreeSet<String>,
    memories: u64,
    files: u64,
}

async fn report(db: &dyn Executor, requested: &[String]) -> Result<Vec<Value>, String> {
    let repo_rows = query_rows(db, "SELECT id, label, status FROM repo ORDER BY label;").await?;
    let mut repos: BTreeMap<String, RepoAggregate> = BTreeMap::new();
    let mut by_alias: BTreeMap<String, String> = BTreeMap::new();
    for row in rows::object_rows(&repo_rows) {
        let id = rows::scalar_string(rows::field(row, "id"));
        if id.is_empty() {
            continue;
        }
        let label = rows::scalar_string(rows::field(row, "label"));
        let status = rows::scalar_string(rows::field(row, "status"));
        let name = repo_name(&label, &id);
        let mut aliases = BTreeSet::new();
        aliases.insert(name.to_lowercase());
        aliases.insert(repo_short(&id).to_lowercase());
        by_alias.insert(name.to_lowercase(), id.clone());
        by_alias.insert(repo_short(&id).to_lowercase(), id.clone());
        repos.insert(
            id.clone(),
            RepoAggregate {
                id,
                name,
                status,
                aliases,
                memories: 0,
                files: 0,
            },
        );
    }

    // `source_file.repo_name` is the display alias written by code ingest and
    // often differs from the repo row label (`ibis` vs `ibis-assistant`).
    let alias_rows = query_rows(
        db,
        "SELECT repo AS key, repo_name AS value FROM source_file \
         WHERE repo_name != NONE GROUP BY repo, repo_name;",
    )
    .await?;
    for row in rows::object_rows(&alias_rows) {
        let repo_id = rows::scalar_string(rows::field(row, "key"));
        let alias = rows::scalar_string(rows::field(row, "value"));
        let key = alias.trim().to_lowercase();
        if key.is_empty() {
            continue;
        }
        if let Some(repo) = repos.get_mut(&repo_id) {
            repo.aliases.insert(key.clone());
            by_alias.insert(key, repo_id);
        }
    }

    let memory_counts = grouped_counts(
        db,
        "SELECT project AS key, count() AS value FROM memory WHERE status = 'current' GROUP BY project;",
    )
    .await?;
    for (project, count) in memory_counts {
        if let Some(repo) = repos.get_mut(&project) {
            repo.memories = repo.memories.saturating_add(count);
        }
    }

    let file_counts = grouped_counts(
        db,
        "SELECT repo_name AS key, count() AS value FROM source_file GROUP BY repo_name;",
    )
    .await?;
    for (alias, count) in file_counts {
        if let Some(repo_id) = by_alias.get(&alias.to_lowercase()) {
            if let Some(repo) = repos.get_mut(repo_id) {
                repo.files = repo.files.saturating_add(count);
            }
        }
    }

    let names = requested_names(requested, &repos);
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let key = name.to_lowercase();
        let repo = by_alias.get(&key).and_then(|id| repos.get(id));
        let memories = repo.map(|row| row.memories).unwrap_or(0);
        let files = repo.map(|row| row.files).unwrap_or(0);
        let in_ibis = repo.is_some() || memories > 0 || files > 0;
        let aliases: Vec<String> = repo
            .map(|row| row.aliases.iter().cloned().collect())
            .unwrap_or_default();
        out.push(json!({
            "name": repo.map(|row| row.name.clone()).unwrap_or(name),
            "aliases": aliases,
            "repo_id": repo.map(|row| row.id.clone()),
            "in_ibis": in_ibis,
            "status": repo.map(|row| row.status.clone()).unwrap_or_default(),
            "memories": memories,
            "files": files,
        }));
    }
    Ok(out)
}

/// Requested labels in input order, de-duplicated case-insensitively; an empty
/// request returns every known repo by canonical name.
fn requested_names(requested: &[String], repos: &BTreeMap<String, RepoAggregate>) -> Vec<String> {
    if requested.is_empty() {
        let mut names: Vec<String> = repos.values().map(|row| row.name.clone()).collect();
        names.sort_by_key(|name| name.to_lowercase());
        return names;
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for name in requested {
        if seen.insert(name.to_lowercase()) {
            out.push(name.clone());
        }
    }
    out
}

/// Display name for a repo row: `label` when present, else the record id's
/// stable suffix (legacy rows).
fn repo_name(label: &str, id: &str) -> String {
    let label = label.trim();
    if !label.is_empty() {
        return label.to_string();
    }
    repo_short(id)
}

fn repo_short(id: &str) -> String {
    let raw = id
        .trim()
        .strip_prefix("repo:")
        .unwrap_or(id)
        .replace(['⟨', '⟩', '?'], "");
    if raw.len() > 8 {
        format!("repo:{}", &raw[raw.len() - 8..])
    } else if raw.is_empty() {
        "repo".to_string()
    } else {
        format!("repo:{raw}")
    }
}

async fn query_rows(db: &dyn Executor, sql: &str) -> Result<Vec<ibis_db::value::Value>, String> {
    let outcome = db
        .smart_query(sql, Vars::new())
        .await
        .map_err(|error| error.to_string())?;
    Ok(rows::normalize_rows(&outcome).unwrap_or_default())
}

async fn grouped_counts(db: &dyn Executor, sql: &str) -> Result<BTreeMap<String, u64>, String> {
    let outcome_rows = query_rows(db, sql).await?;
    let mut out = BTreeMap::new();
    for row in rows::object_rows(&outcome_rows) {
        let key = rows::scalar_string(rows::field(row, "key"));
        if key.is_empty() {
            continue;
        }
        let value = rows::numeric_float(rows::field(row, "value")).max(0.0) as u64;
        out.insert(key, value);
    }
    Ok(out)
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(id: &str, name: &str) -> RepoAggregate {
        RepoAggregate {
            id: id.to_string(),
            name: name.to_string(),
            status: "active".to_string(),
            aliases: BTreeSet::new(),
            memories: 0,
            files: 0,
        }
    }

    #[test]
    fn repo_name_prefers_label_and_falls_back_to_a_short_id() {
        assert_eq!(repo_name("ibis-assistant", "repo:⟨abc⟩"), "ibis-assistant");
        assert_eq!(repo_name("  ", "repo:⟨mem_12345678⟩"), "repo:12345678");
    }

    #[test]
    fn requested_names_preserve_input_order_and_dedupe() {
        let mut repos = BTreeMap::new();
        repos.insert("repo:a".to_string(), repo("repo:a", "Alpha"));
        repos.insert("repo:b".to_string(), repo("repo:b", "Beta"));
        let requested = vec!["Beta".to_string(), "alpha".to_string(), "BETA".to_string()];
        assert_eq!(requested_names(&requested, &repos), vec!["Beta", "alpha"]);
        assert_eq!(requested_names(&[], &repos), vec!["Alpha", "Beta"]);
    }
}
