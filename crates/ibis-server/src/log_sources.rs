//! WQ-11 T2.4 — "Log sources" review and monitor.
//!
//! Read/write API over `log_source`/`log_file` for the Settings **Logs** tab,
//! the `ibis logs sources` CLI and the read-only MCP resource
//! `ibis://logs/sources`:
//!
//! - list + derived state (`auto` | `review` | `manual` | `stale`) with the
//!   evidence the acquisition wrote (`version_ref`, source, confidence,
//!   commit/branch/env, warnings) and the per-source file count;
//! - detail with the source's files;
//! - confirm (optionally applying to every version of the same
//!   `(project_key, source_id)`), mute/unmute and a bulk confirm of the
//!   high-confidence rows;
//! - re-infer returns a **proposal** (the same deterministic acquisition the
//!   ingest path uses) and never writes; the operator decides.
//!
//! The analysis never waits for a confirmation: these endpoints only read or
//! annotate the mapping. Log content is never returned.
//!
//! Mount: the router is merged at the root (absolute paths) so it is available
//! with `log_ingestion.http.mode=sync` too, not only with the async ingest
//! router.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use ibis_core::auth::is_loopback_peer;
use ibis_core::config::Config;
use ibis_db::executor::{Executor, Vars};
use ibis_db::ids::{format_record, format_record_id, is_safe_record_id};
use ibis_db::value::{Datetime, RecordId, SurrealValue, Value, F64, I64};

const SOURCE_TABLE: &str = "log_source";
const AUTO_CONFIDENCE: f64 = 0.8;
const DEFAULT_LIMIT: usize = 200;
const MAX_LIMIT: usize = 1_000;

/// Query string of `GET /api/v1/logs/sources`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListQuery {
    /// `auto|review|manual|stale|all` (case-insensitive; default all).
    pub state: Option<String>,
    pub project: Option<String>,
    pub limit: Option<usize>,
}

/// One source row as the UI/CLI consume it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogSourceView {
    pub id: String,
    pub project: String,
    /// The source pattern/id (`source_id`), shared by every version.
    pub pattern: String,
    pub version_ref: Option<String>,
    pub version_source: Option<String>,
    pub confidence: f64,
    pub resolved_commit: Option<String>,
    pub branch: Option<String>,
    pub env: Option<String>,
    pub host: Option<String>,
    pub warnings: Vec<String>,
    /// Derived `auto|review|manual|stale`.
    pub state: String,
    pub muted: bool,
    /// The newest version of this `(project, pattern)`.
    pub is_current: bool,
    /// `log_file` rows linked to this source.
    pub files: u64,
    /// `has_entry` anomaly occurrences across the source files.
    pub anomalies: u64,
    pub last_seen_at: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub review_note: Option<String>,
    pub confirmed_by: Option<String>,
    pub confirmed_at: Option<String>,
    pub muted_by: Option<String>,
    pub muted_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogSourceList {
    pub generated_at: String,
    /// Counts over every row, before the query filters.
    pub counts: BTreeMap<String, u64>,
    pub sources: Vec<LogSourceView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogSourceFile {
    pub id: String,
    pub file_name: Option<String>,
    pub path: Option<String>,
    pub offset: Option<i64>,
    pub version_ref: Option<String>,
    pub last_seen_at: Option<String>,
    /// `has_entry` anomaly occurrences for this file.
    pub anomalies: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogSourceDetail {
    pub source: LogSourceView,
    pub files: Vec<LogSourceFile>,
    /// At least one file path still exists (re-infer can read a header).
    pub reinfer_available: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ConfirmRequest {
    pub actor: Option<String>,
    pub note: Option<String>,
    /// Apply the confirmation to every version of the same `(project, pattern)`.
    #[serde(default)]
    pub apply_to_pattern: bool,
    /// Optional evidence overrides (the version identity is not editable here).
    pub resolved_commit: Option<String>,
    pub branch: Option<String>,
    pub env: Option<String>,
    pub host: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BulkConfirmRequest {
    /// `auto` (default) confirms every high-confidence current row; `ids`
    /// confirms an explicit set.
    pub state: Option<String>,
    pub project: Option<String>,
    pub ids: Option<Vec<String>>,
    pub actor: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MuteRequest {
    #[serde(default = "default_true")]
    pub muted: bool,
    pub actor: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReinferProposal {
    pub current: LogSourceView,
    pub proposed: ProposedVersion,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposedVersion {
    pub version_ref: Option<String>,
    pub version_source: String,
    pub confidence: f64,
    pub resolved_commit: Option<String>,
    pub branch: Option<String>,
    pub env: Option<String>,
    pub host: Option<String>,
    pub warnings: Vec<String>,
}

/// The wire row of `log_source` (only the fields the review surface needs).
#[derive(Debug, SurrealValue)]
struct LogSourceRow {
    id: RecordId,
    project_key: Option<String>,
    source_id: Option<String>,
    version_ref: Option<String>,
    version_source: Option<String>,
    confidence: Option<F64>,
    resolved_commit: Option<String>,
    branch: Option<String>,
    env: Option<String>,
    host: Option<String>,
    warnings: Option<Vec<String>>,
    review_state: Option<String>,
    review_note: Option<String>,
    confirmed_by: Option<String>,
    confirmed_at: Option<Datetime>,
    muted: Option<bool>,
    muted_by: Option<String>,
    muted_at: Option<Datetime>,
    created_at: Option<Datetime>,
    updated_at: Option<Datetime>,
    last_seen_at: Option<Datetime>,
}

#[derive(Debug, SurrealValue)]
struct FileCountRow {
    log_source: Option<RecordId>,
    files: Option<I64>,
}

#[derive(Debug, SurrealValue)]
struct AnomalyCountRow {
    file: Option<RecordId>,
    log_source: Option<RecordId>,
    anomalies: Option<I64>,
}

#[derive(Debug, SurrealValue)]
struct LogFileRow {
    id: RecordId,
    file_name: Option<String>,
    path: Option<String>,
    offset: Option<I64>,
    version_ref: Option<String>,
    last_seen_at: Option<Datetime>,
}

/// Derived review state. Explicit `manual` wins; a non-current version or a
/// version without a resolved commit is `stale`; high-confidence current rows
/// with no warnings are `auto`; everything else needs review.
fn derive_state(row: &LogSourceRow, is_current: bool) -> &'static str {
    if row.review_state.as_deref() == Some("manual") {
        return "manual";
    }
    if !is_current {
        return "stale";
    }
    let confidence = row.confidence.map(F64::get).unwrap_or(0.0);
    let has_version = row
        .version_ref
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let has_commit = row
        .resolved_commit
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    if has_version && !has_commit {
        return "stale";
    }
    let identified = has_version || has_commit;
    if identified && confidence >= AUTO_CONFIDENCE {
        "auto"
    } else {
        "review"
    }
}

fn source_key(row: &LogSourceRow) -> String {
    format!(
        "{}\u{1f}{}",
        row.project_key.as_deref().unwrap_or_default(),
        row.source_id.as_deref().unwrap_or_default()
    )
}

fn row_id(row: &LogSourceRow) -> String {
    format_record(&row.id)
}

/// The newest row id per `(project_key, source_id)`.
fn current_ids(rows: &[LogSourceRow]) -> HashMap<String, String> {
    let mut best: HashMap<String, (Option<Datetime>, String)> = HashMap::new();
    for row in rows {
        let key = source_key(row);
        let timestamp = row.last_seen_at.or(row.updated_at).or(row.created_at);
        let id = row_id(row);
        match best.get(&key) {
            Some((best_ts, _)) if timestamp <= *best_ts => {}
            _ => {
                best.insert(key, (timestamp, id));
            }
        }
    }
    best.into_iter().map(|(key, (_, id))| (key, id)).collect()
}

fn timestamp(value: Option<Datetime>) -> Option<String> {
    value.map(|value| value.to_string())
}

fn view(row: &LogSourceRow, is_current: bool, files: u64, anomalies: u64) -> LogSourceView {
    let state = derive_state(row, is_current);
    LogSourceView {
        id: row_id(row),
        project: row.project_key.clone().unwrap_or_default(),
        pattern: row.source_id.clone().unwrap_or_default(),
        version_ref: row.version_ref.clone(),
        version_source: row.version_source.clone(),
        confidence: row.confidence.map(F64::get).unwrap_or(0.0),
        resolved_commit: row.resolved_commit.clone(),
        branch: row.branch.clone(),
        env: row.env.clone(),
        host: row.host.clone(),
        warnings: row.warnings.clone().unwrap_or_default(),
        state: state.to_string(),
        muted: row.muted.unwrap_or(false),
        is_current,
        files,
        anomalies,
        last_seen_at: timestamp(row.last_seen_at.or(row.updated_at)),
        created_at: timestamp(row.created_at),
        updated_at: timestamp(row.updated_at),
        review_note: row.review_note.clone(),
        confirmed_by: row.confirmed_by.clone(),
        confirmed_at: timestamp(row.confirmed_at),
        muted_by: row.muted_by.clone(),
        muted_at: timestamp(row.muted_at),
    }
}

fn generated_at() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn db_error(context: &str, error: impl std::fmt::Display) -> String {
    format!("{context}: {error}")
}

async fn load_rows(db: &dyn Executor, limit: usize) -> Result<Vec<LogSourceRow>, String> {
    let sql = format!(
        "SELECT * FROM {SOURCE_TABLE} \
         ORDER BY last_seen_at DESC, updated_at DESC LIMIT {limit};"
    );
    db.smart_query(&sql, Vars::new())
        .await
        .map_err(|error| db_error("log_source list", error))?
        .rows(&sql)
        .map_err(|error| db_error("log_source decode", error))
}

async fn load_one(db: &dyn Executor, id: &str) -> Result<LogSourceRow, String> {
    let sql = format!("SELECT * FROM {id};");
    let rows: Vec<LogSourceRow> = db
        .smart_query(&sql, Vars::new())
        .await
        .map_err(|error| db_error("log_source read", error))?
        .rows(&sql)
        .map_err(|error| db_error("log_source decode", error))?;
    rows.into_iter()
        .next()
        .ok_or_else(|| format!("log source {id} not found"))
}

async fn load_siblings(db: &dyn Executor, row: &LogSourceRow) -> Result<Vec<LogSourceRow>, String> {
    let sql = format!(
        "SELECT * FROM {SOURCE_TABLE} WHERE project_key = $project_key \
         AND source_id = $source_id;"
    );
    let mut vars = Vars::new();
    vars.insert(
        "project_key".into(),
        Value::from_t(row.project_key.clone().unwrap_or_default()),
    );
    vars.insert(
        "source_id".into(),
        Value::from_t(row.source_id.clone().unwrap_or_default()),
    );
    db.smart_query(&sql, vars)
        .await
        .map_err(|error| db_error("log_source siblings", error))?
        .rows(&sql)
        .map_err(|error| db_error("log_source siblings decode", error))
}

async fn load_file_counts(db: &dyn Executor) -> Result<HashMap<String, u64>, String> {
    let sql = "SELECT log_source, count() AS files FROM log_file \
               WHERE log_source != NONE GROUP BY log_source;";
    let rows: Vec<FileCountRow> = db
        .smart_query(sql, Vars::new())
        .await
        .map_err(|error| db_error("log_file counts", error))?
        .rows(sql)
        .map_err(|error| db_error("log_file counts decode", error))?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let id = row.log_source.as_ref().map(format_record)?;
            Some((id, row.files.map(I64::get).unwrap_or(0).max(0) as u64))
        })
        .collect())
}

/// Anomaly occurrences per source, through the `has_entry` edge (WQ-11 T2.4).
async fn load_anomaly_counts(db: &dyn Executor) -> Result<HashMap<String, u64>, String> {
    let sql = "SELECT in.log_source AS log_source, count() AS anomalies FROM has_entry \
               GROUP BY in.log_source;";
    let rows: Vec<AnomalyCountRow> = db
        .smart_query(sql, Vars::new())
        .await
        .map_err(|error| db_error("log_entry anomaly counts", error))?
        .rows(sql)
        .map_err(|error| db_error("log_entry anomaly counts decode", error))?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let id = row.log_source.as_ref().map(format_record)?;
            Some((id, row.anomalies.map(I64::get).unwrap_or(0).max(0) as u64))
        })
        .collect())
}

/// Anomaly occurrences per file, for the detail panel.
async fn load_file_anomaly_counts(db: &dyn Executor) -> Result<HashMap<String, u64>, String> {
    let sql = "SELECT in AS file, count() AS anomalies FROM has_entry GROUP BY in;";
    let rows: Vec<AnomalyCountRow> = db
        .smart_query(sql, Vars::new())
        .await
        .map_err(|error| db_error("log_entry file anomaly counts", error))?
        .rows(sql)
        .map_err(|error| db_error("log_entry file anomaly counts decode", error))?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let id = row.file.as_ref().map(format_record)?;
            Some((id, row.anomalies.map(I64::get).unwrap_or(0).max(0) as u64))
        })
        .collect())
}

async fn load_files(db: &dyn Executor, id: &str) -> Result<Vec<LogFileRow>, String> {
    let sql = format!(
        "SELECT id, file_name, path, offset, version_ref, last_seen_at \
         FROM log_file WHERE log_source = {id} ORDER BY last_seen_at DESC;"
    );
    db.smart_query(&sql, Vars::new())
        .await
        .map_err(|error| db_error("log_file list", error))?
        .rows(&sql)
        .map_err(|error| db_error("log_file list decode", error))
}

fn source_record_id(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty log source id".to_string());
    }
    let key = if let Some((table, key)) = raw.split_once(':') {
        if table != SOURCE_TABLE {
            return Err(format!("not a log source id: {raw:?}"));
        }
        key
    } else {
        raw
    };
    let key = key.trim();
    // The list/detail payloads carry the canonical `⟨key⟩` form (4.0 string
    // record ids); accept the ASCII `?key?` rendering and a bare key too.
    let key = key
        .strip_prefix('?')
        .and_then(|value| value.strip_suffix('?'))
        .or_else(|| {
            key.strip_prefix('\u{27e8}')
                .and_then(|value| value.strip_suffix('\u{27e9}'))
        })
        .unwrap_or(key);
    if key.contains(':') {
        return Err(format!("unsafe log source id {raw:?}"));
    }
    let id = format_record_id(SOURCE_TABLE, key);
    if !is_safe_record_id(&id) {
        return Err(format!("unsafe log source id {raw:?}"));
    }
    Ok(id)
}

fn record_values(ids: &[String]) -> Result<Value, String> {
    let mut values = Vec::with_capacity(ids.len());
    for id in ids {
        if !is_safe_record_id(id) {
            return Err(format!("unsafe log source id {id:?}"));
        }
        let (table, key) = id
            .split_once(':')
            .ok_or_else(|| format!("malformed log source id {id:?}"))?;
        if table != SOURCE_TABLE {
            return Err(format!("not a log source id: {id:?}"));
        }
        values.push(Value::RecordId(RecordId::new(
            table,
            key.trim_matches(|c| c == '\u{27e8}' || c == '\u{27e9}' || c == '?'),
        )));
    }
    Ok(Value::from_t(values))
}

fn apply_filters(
    rows: &[LogSourceRow],
    current: &HashMap<String, String>,
    counts_map: &HashMap<String, u64>,
    anomaly_map: &HashMap<String, u64>,
    query: &ListQuery,
) -> LogSourceList {
    let wanted_state = query
        .state
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let wanted_project = query
        .project
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut counts: BTreeMap<String, u64> = BTreeMap::from([
        ("auto".to_string(), 0),
        ("review".to_string(), 0),
        ("manual".to_string(), 0),
        ("stale".to_string(), 0),
        ("muted".to_string(), 0),
        ("anomalies".to_string(), 0),
    ]);
    let mut sources = Vec::new();
    for row in rows {
        let key = source_key(row);
        let is_current = current
            .get(&key)
            .map(|id| id == &row_id(row))
            .unwrap_or(true);
        let state = derive_state(row, is_current);
        *counts.entry(state.to_string()).or_insert(0) += 1;
        if row.muted.unwrap_or(false) {
            *counts.entry("muted".to_string()).or_insert(0) += 1;
        }
        if let Some(wanted) = &wanted_state {
            if wanted != "all" && wanted != state {
                continue;
            }
        }
        if let Some(project) = wanted_project {
            if !row
                .project_key
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case(project))
            {
                continue;
            }
        }
        let files = counts_map.get(&row_id(row)).copied().unwrap_or(0);
        let anomalies = anomaly_map.get(&row_id(row)).copied().unwrap_or(0);
        *counts.entry("anomalies".to_string()).or_insert(0) += anomalies;
        sources.push(view(row, is_current, files, anomalies));
    }
    LogSourceList {
        generated_at: generated_at(),
        counts,
        sources,
    }
}

/// Lists the sources with derived state, counts and per-source file counts.
pub async fn list_sources(
    db: Option<&dyn Executor>,
    query: &ListQuery,
) -> Result<LogSourceList, String> {
    let db = db.ok_or_else(|| "database not connected".to_string())?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let rows = load_rows(db, limit).await?;
    let counts_map = load_file_counts(db).await.unwrap_or_default();
    let anomaly_map = load_anomaly_counts(db).await.unwrap_or_default();
    let current = current_ids(&rows);
    Ok(apply_filters(
        &rows,
        &current,
        &counts_map,
        &anomaly_map,
        query,
    ))
}

/// One source with its files and the current-version flag.
pub async fn detail_source(
    db: Option<&dyn Executor>,
    raw_id: &str,
) -> Result<LogSourceDetail, String> {
    let db = db.ok_or_else(|| "database not connected".to_string())?;
    let id = source_record_id(raw_id)?;
    let row = load_one(db, &id).await?;
    let siblings = load_siblings(db, &row).await.unwrap_or_else(|_| vec![]);
    let current = current_ids(&siblings);
    let is_current = current
        .get(&source_key(&row))
        .map(|current_id| current_id == &row_id(&row))
        .unwrap_or(true);
    let files = load_files(db, &id).await.unwrap_or_default();
    let counts_map = load_file_counts(db).await.unwrap_or_default();
    let anomaly_map = load_anomaly_counts(db).await.unwrap_or_default();
    let file_anomalies = load_file_anomaly_counts(db).await.unwrap_or_default();
    let source = view(
        &row,
        is_current,
        counts_map.get(&row_id(&row)).copied().unwrap_or(0),
        anomaly_map.get(&row_id(&row)).copied().unwrap_or(0),
    );
    let reinfer_available = files.iter().any(|file| {
        file.path
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty())
    });
    Ok(LogSourceDetail {
        files: files
            .into_iter()
            .map(|file| {
                let file_id = format_record(&file.id);
                let anomalies = file_anomalies.get(&file_id).copied().unwrap_or(0);
                LogSourceFile {
                    id: file_id,
                    file_name: file.file_name,
                    path: file.path,
                    offset: file.offset.map(I64::get),
                    version_ref: file.version_ref,
                    last_seen_at: timestamp(file.last_seen_at),
                    anomalies,
                }
            })
            .collect(),
        source,
        reinfer_available,
    })
}

/// Confirms one source (optionally every version of the same pattern).
pub async fn confirm_source(
    db: Option<&dyn Executor>,
    raw_id: &str,
    request: &ConfirmRequest,
) -> Result<LogSourceList, String> {
    let db = db.ok_or_else(|| "database not connected".to_string())?;
    let id = source_record_id(raw_id)?;
    let row = load_one(db, &id).await?;
    let actor = request
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("operator");
    let mut sets = vec![
        "review_state = 'manual'".to_string(),
        "confirmed_by = $actor".to_string(),
        "confirmed_at = time::now()".to_string(),
        "muted = false".to_string(),
        "updated_at = time::now()".to_string(),
    ];
    let mut vars = Vars::new();
    vars.insert("actor".into(), Value::from_t(actor));
    if let Some(note) = request
        .note
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        sets.push("review_note = $note".to_string());
        vars.insert("note".into(), Value::from_t(note));
    }
    for (field, value) in [
        ("resolved_commit", request.resolved_commit.as_deref()),
        ("branch", request.branch.as_deref()),
        ("env", request.env.as_deref()),
        ("host", request.host.as_deref()),
    ] {
        if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
            sets.push(format!("{field} = ${field}"));
            vars.insert(field.to_string(), Value::from_t(value));
        }
    }
    let target = if request.apply_to_pattern {
        vars.insert(
            "project_key".into(),
            Value::from_t(row.project_key.clone().unwrap_or_default()),
        );
        vars.insert(
            "source_id".into(),
            Value::from_t(row.source_id.clone().unwrap_or_default()),
        );
        format!("{SOURCE_TABLE} WHERE project_key = $project_key AND source_id = $source_id")
    } else {
        id
    };
    let (table, where_clause) = match target.split_once(" WHERE ") {
        Some((table, filter)) => (table.to_string(), Some(filter.to_string())),
        None => (target, None),
    };
    let sql = match where_clause {
        Some(filter) => format!(
            "UPDATE {table} SET {} WHERE {filter} RETURN AFTER;",
            sets.join(", ")
        ),
        None => format!("UPDATE {table} SET {} RETURN AFTER;", sets.join(", ")),
    };
    let _: Vec<LogSourceRow> = db
        .smart_query(&sql, vars)
        .await
        .map_err(|error| db_error("log_source confirm", error))?
        .rows(&sql)
        .map_err(|error| db_error("log_source confirm decode", error))?;
    list_sources(Some(db), &ListQuery::default()).await
}

/// Mutes or unmutes one source.
pub async fn mute_source(
    db: Option<&dyn Executor>,
    raw_id: &str,
    request: &MuteRequest,
) -> Result<LogSourceList, String> {
    let db = db.ok_or_else(|| "database not connected".to_string())?;
    let id = source_record_id(raw_id)?;
    let actor = request
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("operator");
    let sql = format!(
        "UPDATE {id} SET muted = $muted, muted_by = $actor, muted_at = time::now(), \
         updated_at = time::now() RETURN AFTER;"
    );
    let mut vars = Vars::new();
    vars.insert("muted".into(), Value::Bool(request.muted));
    vars.insert("actor".into(), Value::from_t(actor));
    let _: Vec<LogSourceRow> = db
        .smart_query(&sql, vars)
        .await
        .map_err(|error| db_error("log_source mute", error))?
        .rows(&sql)
        .map_err(|error| db_error("log_source mute decode", error))?;
    list_sources(Some(db), &ListQuery::default()).await
}

/// Bulk confirmation: explicit ids or every current high-confidence row.
pub async fn bulk_confirm(
    db: Option<&dyn Executor>,
    request: &BulkConfirmRequest,
) -> Result<LogSourceList, String> {
    let db = db.ok_or_else(|| "database not connected".to_string())?;
    let mut ids = Vec::new();
    if let Some(explicit) = &request.ids {
        for id in explicit {
            ids.push(source_record_id(id)?);
        }
    } else {
        let rows = load_rows(db, MAX_LIMIT).await?;
        let current = current_ids(&rows);
        let wanted_project = request
            .project
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        for row in &rows {
            if row.muted.unwrap_or(false) {
                continue;
            }
            let is_current = current
                .get(&source_key(row))
                .map(|current_id| current_id == &row_id(row))
                .unwrap_or(true);
            if derive_state(row, is_current) != "auto" {
                continue;
            }
            if let Some(project) = wanted_project {
                if !row
                    .project_key
                    .as_deref()
                    .is_some_and(|value| value.eq_ignore_ascii_case(project))
                {
                    continue;
                }
            }
            ids.push(row_id(row));
        }
    }
    if ids.is_empty() {
        return list_sources(Some(db), &ListQuery::default()).await;
    }
    let actor = request
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("operator");
    let mut sets = vec![
        "review_state = 'manual'".to_string(),
        "confirmed_by = $actor".to_string(),
        "confirmed_at = time::now()".to_string(),
        "muted = false".to_string(),
        "updated_at = time::now()".to_string(),
    ];
    let mut vars = Vars::new();
    vars.insert("actor".into(), Value::from_t(actor));
    vars.insert("ids".into(), record_values(&ids)?);
    if let Some(note) = request
        .note
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        sets.push("review_note = $note".to_string());
        vars.insert("note".into(), Value::from_t(note));
    }
    let sql = format!("UPDATE $ids SET {} RETURN AFTER;", sets.join(", "));
    let _: Vec<LogSourceRow> = db
        .smart_query(&sql, vars)
        .await
        .map_err(|error| db_error("log_source bulk confirm", error))?
        .rows(&sql)
        .map_err(|error| db_error("log_source bulk confirm decode", error))?;
    list_sources(Some(db), &ListQuery::default()).await
}

/// Re-infers the version of the first existing file; read-only proposal.
pub async fn reinfer_source(
    cfg: &Config,
    db: Option<&dyn Executor>,
    raw_id: &str,
) -> Result<ReinferProposal, String> {
    let db = db.ok_or_else(|| "database not connected".to_string())?;
    let id = source_record_id(raw_id)?;
    let row = load_one(db, &id).await?;
    let files = load_files(db, &id).await.unwrap_or_default();
    let path = files
        .iter()
        .filter_map(|file| file.path.as_deref())
        .find(|path| !path.trim().is_empty() && std::path::Path::new(path).is_file())
        .ok_or_else(|| {
            "no existing file path for this source; re-infer needs the log header".to_string()
        })?;
    let project = row.project_key.clone().unwrap_or_default();
    let acquisition = ibis_ingest_logs::infer_version(cfg, path, &project)
        .await
        .ok_or_else(|| {
            "version inference is disabled (log_ingestion.version_aware.enabled=false)".to_string()
        })?;
    let current = view(
        &row,
        true,
        load_file_counts(db)
            .await
            .unwrap_or_default()
            .get(&row_id(&row))
            .copied()
            .unwrap_or(0),
        load_anomaly_counts(db)
            .await
            .unwrap_or_default()
            .get(&row_id(&row))
            .copied()
            .unwrap_or(0),
    );
    let proposed = ProposedVersion {
        version_ref: acquisition.version_ref.clone(),
        version_source: acquisition.version_source.clone(),
        confidence: acquisition.confidence,
        resolved_commit: acquisition.resolved_commit.clone(),
        branch: acquisition.branch.clone(),
        env: acquisition.env.clone(),
        host: acquisition.host.clone(),
        warnings: acquisition.warnings.clone(),
    };
    let changed = current.version_ref != proposed.version_ref
        || current.resolved_commit != proposed.resolved_commit
        || (current.confidence - proposed.confidence).abs() > f64::EPSILON;
    Ok(ReinferProposal {
        current,
        proposed,
        changed,
    })
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct SourceState {
    cfg: Arc<Config>,
    db: Option<Arc<dyn Executor>>,
}

fn loopback(connect: &ConnectInfo<std::net::SocketAddr>) -> bool {
    is_loopback_peer(&connect.0.to_string())
}

fn review_enabled(state: &SourceState) -> bool {
    state.cfg.log_ingestion.review.enabled
}

fn review_disabled() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({
            "error": {
                "code": "review_disabled",
                "message": "log_ingestion.review.enabled=false",
                "action": "Set log_ingestion.review.enabled=true in config.json and restart the daemon."
            }
        })),
    )
        .into_response()
}

fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "error": {
                "code": "loopback_only",
                "message": "log source actions are loopback-only",
                "action": "Open the Settings UI on the local machine."
            }
        })),
    )
        .into_response()
}

fn bad_request(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({
            "error": {"code": "invalid_source", "message": message, "action": "Check the source id."}
        })),
    )
        .into_response()
}

fn server_error(message: String) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({
            "error": {"code": "log_sources_unavailable", "message": message, "action": "Check the database and retry."}
        })),
    )
        .into_response()
}

async fn list_handler(
    State(state): State<SourceState>,
    Query(query): Query<ListQuery>,
) -> Response {
    if !review_enabled(&state) {
        return review_disabled();
    }
    match list_sources(state.db.as_deref(), &query).await {
        Ok(list) => Json(list).into_response(),
        Err(error) => server_error(error),
    }
}

async fn detail_handler(State(state): State<SourceState>, Path(id): Path<String>) -> Response {
    if !review_enabled(&state) {
        return review_disabled();
    }
    match detail_source(state.db.as_deref(), &id).await {
        Ok(detail) => Json(detail).into_response(),
        Err(error) if error.contains("not found") => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response(),
        Err(error) => server_error(error),
    }
}

async fn confirm_handler(
    State(state): State<SourceState>,
    Path(id): Path<String>,
    connect: ConnectInfo<std::net::SocketAddr>,
    Json(request): Json<ConfirmRequest>,
) -> Response {
    if !loopback(&connect) {
        return forbidden();
    }
    if !review_enabled(&state) {
        return review_disabled();
    }
    match confirm_source(state.db.as_deref(), &id, &request).await {
        Ok(list) => Json(list).into_response(),
        Err(error) => bad_request(error),
    }
}

async fn bulk_confirm_handler(
    State(state): State<SourceState>,
    connect: ConnectInfo<std::net::SocketAddr>,
    Json(request): Json<BulkConfirmRequest>,
) -> Response {
    if !loopback(&connect) {
        return forbidden();
    }
    if !review_enabled(&state) {
        return review_disabled();
    }
    match bulk_confirm(state.db.as_deref(), &request).await {
        Ok(list) => Json(list).into_response(),
        Err(error) => bad_request(error),
    }
}

async fn mute_handler(
    State(state): State<SourceState>,
    Path(id): Path<String>,
    connect: ConnectInfo<std::net::SocketAddr>,
    Json(request): Json<MuteRequest>,
) -> Response {
    if !loopback(&connect) {
        return forbidden();
    }
    if !review_enabled(&state) {
        return review_disabled();
    }
    match mute_source(state.db.as_deref(), &id, &request).await {
        Ok(list) => Json(list).into_response(),
        Err(error) => bad_request(error),
    }
}

async fn reinfer_handler(
    State(state): State<SourceState>,
    Path(id): Path<String>,
    connect: ConnectInfo<std::net::SocketAddr>,
) -> Response {
    if !loopback(&connect) {
        return forbidden();
    }
    if !review_enabled(&state) {
        return review_disabled();
    }
    match reinfer_source(&state.cfg, state.db.as_deref(), &id).await {
        Ok(proposal) => Json(proposal).into_response(),
        Err(error) if error.contains("no existing file path") => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response(),
        Err(error) => bad_request(error),
    }
}

/// The log-sources router with absolute paths.
pub fn router(cfg: Arc<Config>, db: Option<Arc<dyn Executor>>) -> Router {
    let state = SourceState { cfg, db };
    Router::new()
        .route("/api/v1/logs/sources", get(list_handler))
        .route("/api/v1/logs/sources/confirm", post(bulk_confirm_handler))
        .route("/api/v1/logs/sources/{id}", get(detail_handler))
        .route("/api/v1/logs/sources/{id}/confirm", post(confirm_handler))
        .route("/api/v1/logs/sources/{id}/mute", post(mute_handler))
        .route("/api/v1/logs/sources/{id}/reinfer", post(reinfer_handler))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

/// `ibis logs sources [list|show|confirm|mute|reinfer|bulk-confirm]`.
///
/// Prints JSON with `--json`, a compact table otherwise. Exit codes: 0
/// success, 2 usage/HTTP/parse failure.
pub fn run_log_sources_cli(args: &[String]) -> i32 {
    let cfg = Config::load();
    let (positionals, flags) = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("logs sources: {error}");
            usage();
            return 2;
        }
    };
    let command = positionals.first().map(String::as_str).unwrap_or("list");
    let base = flags
        .get("--url")
        .cloned()
        .unwrap_or_else(|| default_base_url(&cfg));
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("logs sources: cannot start the async runtime: {error}");
            return 2;
        }
    };
    let result = runtime.block_on(async {
        match command {
            "list" => {
                let mut query = Vec::new();
                for (flag, key) in [
                    ("--state", "state"),
                    ("--project", "project"),
                    ("--limit", "limit"),
                ] {
                    if let Some(value) = flags.get(flag) {
                        query.push(format!("{key}={}", url_encode(value)));
                    }
                }
                let suffix = if query.is_empty() {
                    String::new()
                } else {
                    format!("?{}", query.join("&"))
                };
                let url = join_path(&base, &format!("/api/v1/logs/sources{suffix}"));
                let value = http_json(reqwest::Method::GET, &url, None).await?;
                if flags.contains_key("--json") {
                    print_json(&value)?;
                } else {
                    print_source_table(&value)?;
                }
                Ok(())
            }
            "show" => {
                let id = positionals.get(1).ok_or("show needs a source id")?;
                let url = join_path(&base, &format!("/api/v1/logs/sources/{}", url_encode(id)));
                let value = http_json(reqwest::Method::GET, &url, None).await?;
                if flags.contains_key("--json") {
                    print_json(&value)?;
                } else {
                    print_detail(&value)?;
                }
                Ok(())
            }
            "confirm" => {
                let id = positionals.get(1).ok_or("confirm needs a source id")?;
                let body = serde_json::json!({
                    "actor": flags.get("--actor").cloned().unwrap_or_else(|| "cli".into()),
                    "note": flags.get("--note").cloned(),
                    "apply_to_pattern": flags.contains_key("--pattern"),
                });
                let url = join_path(
                    &base,
                    &format!("/api/v1/logs/sources/{}/confirm", url_encode(id)),
                );
                let value = http_json(reqwest::Method::POST, &url, Some(body)).await?;
                print_json(&value)?;
                Ok(())
            }
            "mute" => {
                let id = positionals.get(1).ok_or("mute needs a source id")?;
                let body = serde_json::json!({
                    "muted": !flags.contains_key("--off"),
                    "actor": flags.get("--actor").cloned().unwrap_or_else(|| "cli".into()),
                });
                let url = join_path(
                    &base,
                    &format!("/api/v1/logs/sources/{}/mute", url_encode(id)),
                );
                let value = http_json(reqwest::Method::POST, &url, Some(body)).await?;
                print_json(&value)?;
                Ok(())
            }
            "reinfer" => {
                let id = positionals.get(1).ok_or("reinfer needs a source id")?;
                let url = join_path(
                    &base,
                    &format!("/api/v1/logs/sources/{}/reinfer", url_encode(id)),
                );
                let value =
                    http_json(reqwest::Method::POST, &url, Some(serde_json::json!({}))).await?;
                print_json(&value)?;
                Ok(())
            }
            "bulk-confirm" => {
                let body = serde_json::json!({
                    "state": "auto",
                    "project": flags.get("--project").cloned(),
                    "actor": flags.get("--actor").cloned().unwrap_or_else(|| "cli".into()),
                });
                let url = join_path(&base, "/api/v1/logs/sources/confirm");
                let value = http_json(reqwest::Method::POST, &url, Some(body)).await?;
                print_json(&value)?;
                Ok(())
            }
            other => Err(format!("unknown subcommand {other:?}")),
        }
    });
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("logs sources: {error}");
            2
        }
    }
}

fn usage() {
    eprintln!(
        "Usage: ibis logs sources [list] [--state auto|review|manual|stale] [--project <p>] \
         [--limit N] [--json] [--url <http://host:port>]\n\
         \x20      ibis logs sources show <id> [--json]\n\
         \x20      ibis logs sources confirm <id> [--note <text>] [--pattern] [--actor <name>]\n\
         \x20      ibis logs sources mute <id> [--off] [--actor <name>]\n\
         \x20      ibis logs sources reinfer <id>\n\
         \x20      ibis logs sources bulk-confirm [--project <p>] [--actor <name>]"
    );
}

fn parse_args(args: &[String]) -> Result<(Vec<String>, HashMap<String, String>), String> {
    let mut positionals = Vec::new();
    let mut flags = HashMap::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if let Some(rest) = arg.strip_prefix("--") {
            let (name, inline) = match rest.split_once('=') {
                Some((name, value)) => (format!("--{name}"), Some(value.to_string())),
                None => (format!("--{rest}"), None),
            };
            if matches!(name.as_str(), "--json" | "--pattern" | "--off") {
                flags.insert(name, "true".to_string());
                index += 1;
                continue;
            }
            let value = match inline {
                Some(value) => value,
                None => {
                    let value = args
                        .get(index + 1)
                        .ok_or_else(|| format!("{name} needs a value"))?;
                    index += 1;
                    value.clone()
                }
            };
            flags.insert(name, value);
        } else {
            positionals.push(arg.clone());
        }
        index += 1;
    }
    Ok((positionals, flags))
}

fn default_base_url(cfg: &Config) -> String {
    let mut host = cfg.bind_address.trim().to_string();
    if host.is_empty() || host == "0.0.0.0" {
        host = "127.0.0.1".to_string();
    } else if host == "::" {
        host = "[::1]".to_string();
    } else if host.contains(':') && !host.starts_with('[') {
        host = format!("[{host}]");
    }
    format!("http://{host}:{}", cfg.port)
}

fn join_path(base: &str, path: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), path)
}

fn url_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':' => {
                encoded.push(*byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

async fn http_json(
    method: reqwest::Method,
    url: &str,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|error| format!("cannot build the HTTP client: {error}"))?;
    let mut request = client.request(method, url);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("request {url} failed: {error}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| format!("request {url}: cannot read the body: {error}"))?;
    if !status.is_success() {
        return Err(format!("request {url} returned HTTP {status}: {text}"));
    }
    serde_json::from_str(&text)
        .map_err(|error| format!("request {url} returned invalid JSON: {error}"))
}

fn print_json(value: &serde_json::Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| format!("cannot render JSON: {error}"))?;
    println!("{text}");
    Ok(())
}

fn print_source_table(value: &serde_json::Value) -> Result<(), String> {
    let sources = value
        .get("sources")
        .and_then(serde_json::Value::as_array)
        .ok_or("payload has no sources array")?;
    println!(
        "{:<8} {:<5} {:<14} {:<18} {:<12} {:>5}  LAST SEEN",
        "STATE", "CONF", "PROJECT", "PATTERN", "VERSION", "FILES"
    );
    for source in sources {
        let text = |key: &str| {
            source
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-")
                .to_string()
        };
        let confidence = source
            .get("confidence")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        let files = source
            .get("files")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let muted = source
            .get("muted")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let state = if muted {
            format!("{}+mute", text("state"))
        } else {
            text("state")
        };
        println!(
            "{:<8} {:<5.2} {:<14} {:<18} {:<12} {:>5}  {}",
            state,
            confidence,
            text("project"),
            text("pattern"),
            text("version_ref"),
            files,
            text("last_seen_at")
        );
    }
    if let Some(counts) = value.get("counts").and_then(serde_json::Value::as_object) {
        let summary = counts
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(" ");
        eprintln!("log sources: {summary}");
    }
    Ok(())
}

fn print_detail(value: &serde_json::Value) -> Result<(), String> {
    let source = value.get("source").ok_or("payload has no source")?;
    let text = |key: &str| {
        source
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("-")
            .to_string()
    };
    println!("id          {}", text("id"));
    println!("state       {}", text("state"));
    println!("project     {}", text("project"));
    println!("pattern     {}", text("pattern"));
    println!(
        "version     {} ({})",
        text("version_ref"),
        text("version_source")
    );
    println!(
        "confidence  {:.2}",
        source
            .get("confidence")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0)
    );
    println!("commit      {}", text("resolved_commit"));
    println!("branch/env  {} / {}", text("branch"), text("env"));
    println!("last seen   {}", text("last_seen_at"));
    if let Some(files) = value.get("files").and_then(serde_json::Value::as_array) {
        println!("files       {}", files.len());
        for file in files {
            println!(
                "  {}  {}  offset={}",
                file.get("file_name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("-"),
                file.get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("-"),
                file.get("offset")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0)
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        id: &str,
        project: &str,
        source: &str,
        version: Option<&str>,
        commit: Option<&str>,
        confidence: f64,
        warnings: Vec<&str>,
    ) -> LogSourceRow {
        LogSourceRow {
            id: RecordId::new("log_source", id),
            project_key: Some(project.to_string()),
            source_id: Some(source.to_string()),
            version_ref: version.map(str::to_string),
            version_source: Some("log_header".to_string()),
            confidence: Some(F64(confidence)),
            resolved_commit: commit.map(str::to_string),
            branch: None,
            env: None,
            host: None,
            warnings: Some(warnings.into_iter().map(str::to_string).collect()),
            review_state: None,
            review_note: None,
            confirmed_by: None,
            confirmed_at: None,
            muted: None,
            muted_by: None,
            muted_at: None,
            created_at: None,
            updated_at: None,
            last_seen_at: None,
        }
    }

    #[test]
    fn high_confidence_current_rows_are_auto() {
        let row = row(
            "a",
            "acme",
            "api",
            Some("1.2.3"),
            Some("4c1d9ab"),
            0.9,
            vec![],
        );
        assert_eq!(derive_state(&row, true), "auto");
    }

    #[test]
    fn low_confidence_needs_review_and_warnings_are_evidence() {
        let low = row(
            "a",
            "acme",
            "api",
            Some("1.2.3"),
            Some("4c1d9ab"),
            0.6,
            vec![],
        );
        assert_eq!(derive_state(&low, true), "review");
        let warned = row(
            "a",
            "acme",
            "api",
            Some("1.2.3"),
            Some("4c1d9ab"),
            0.9,
            vec!["x"],
        );
        assert_eq!(derive_state(&warned, true), "auto");
    }

    #[test]
    fn unknown_version_needs_review_and_missing_commit_is_stale() {
        let unknown = row("a", "acme", "api", None, None, 0.2, vec![]);
        assert_eq!(derive_state(&unknown, true), "review");
        let no_commit = row("a", "acme", "api", Some("1.2.3"), None, 0.9, vec![]);
        assert_eq!(derive_state(&no_commit, true), "stale");
    }

    #[test]
    fn older_versions_and_explicit_manual_win() {
        let old = row(
            "a",
            "acme",
            "api",
            Some("1.2.3"),
            Some("4c1d9ab"),
            0.9,
            vec![],
        );
        assert_eq!(derive_state(&old, false), "stale");
        let mut manual = row(
            "a",
            "acme",
            "api",
            Some("1.2.3"),
            Some("4c1d9ab"),
            0.9,
            vec![],
        );
        manual.review_state = Some("manual".into());
        assert_eq!(derive_state(&manual, false), "manual");
    }

    #[test]
    fn current_id_picks_the_newest_timestamp() {
        let mut old = row("old", "acme", "api", Some("1"), Some("a"), 0.9, vec![]);
        old.last_seen_at = Some(Datetime::from_timestamp(10, 0).unwrap());
        let mut new = row("new", "acme", "api", Some("2"), Some("b"), 0.9, vec![]);
        new.last_seen_at = Some(Datetime::from_timestamp(20, 0).unwrap());
        let current = current_ids(&[old, new]);
        let expected = format_record_id("log_source", "new");
        assert_eq!(
            current.get("acme\u{1f}api").map(String::as_str),
            Some(expected.as_str())
        );
    }

    #[test]
    fn source_record_id_accepts_a_bare_key_and_rejects_unsafe_input() {
        assert!(source_record_id("abc123").is_ok());
        assert!(source_record_id("log_source:abc123").is_ok());
        assert!(source_record_id("x; DROP TABLE log_source").is_err());
        assert!(source_record_id("").is_err());
    }

    #[test]
    fn source_record_id_normalizes_the_canonical_wrapped_key() {
        let canonical = "log_source:\u{27e8}77d00a1168789f97\u{27e9}";
        for raw in [
            "log_source:?77d00a1168789f97?",
            canonical,
            "log_source:77d00a1168789f97",
            "77d00a1168789f97",
        ] {
            assert_eq!(source_record_id(raw).unwrap(), canonical, "{raw:?}");
        }
        assert!(source_record_id("memory:?abc?").is_err());
        assert!(source_record_id("log_source:?abc").is_err());
        assert!(source_record_id("log_source:abc?").is_err());
        assert!(source_record_id("log_source:?a b?").is_err());
    }

    #[test]
    fn record_values_accept_the_canonical_wrapped_key() {
        assert!(record_values(&[
            "log_source:\u{27e8}abc\u{27e9}".to_string(),
            "log_source:\u{27e8}def\u{27e9}".to_string(),
        ])
        .is_ok());
    }
}
