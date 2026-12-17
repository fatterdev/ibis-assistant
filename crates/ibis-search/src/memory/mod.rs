//! Typed-memory core. One file
//! ≈ one Rust module:
//!
//! | file | Rust module | Port group |
//! |---|---|---|
//! | | this module | 2 |
//! | | [`add`] | 2 |
//! | | [`queries`] | 2 |
//! | | [`gitbound`] | 2 |
//! | | [`lifecycle`] | 2 |
//! | | [`session`] | 2 |
//! | | [`working_state`] | 2 |
//! | | [`capture`] | 2 |
//! | | [`capture_policy`] | 2 (WQ-12 T0.1) |
//! | | [`redaction`] | 2 (WQ-12 T0.1) |
//! | | [`projection`] | 2 |
//! | | [`scope`] | 2 (WQ-13 B3) |
//! | | [`claim_store`] | 3 |
//! | | [`claim_notes`] | 3 |
//! | | [`claim_tree`] | 3 |
//! | | [`asof`] | 4 |
//! | | [`temporal`] | 1* (needed by the ask core) |
//! | | [`askref`] | 4 |
//! | | [`ancestry`] | 4 |
//! | | [`kdiff`] | 4 |
//! | | [`hotcache`] | 5 |
//! | | [`insights`] | 6 |
//! | | [`rules`] | 6 |
//! | | [`design`] | 6 |
//! | | [`export`] | 6 |
//! | | [`import`] | 6 |
//! | | [`share`] | 6 |
//! | | [`workstream`] | 2 |

pub mod activity;
pub mod add;
pub mod ancestry;
pub mod askref;
pub mod asof;
pub mod capture;
pub mod capture_policy;
pub mod claim_notes;
pub mod claim_store;
pub mod claim_tree;
pub mod design;
pub mod details;
pub mod dynamics;
pub mod export;
pub mod gitbound;
pub mod harness;
pub mod hotcache;
pub mod import;
pub mod insights;
pub mod kdiff;
pub mod learning;
pub mod lifecycle;
pub mod observations;
pub mod payload;
pub mod projection;
pub mod queries;
pub mod redaction;
pub mod rules;
pub mod scope;
pub mod session;
pub mod share;
pub mod temporal;
pub mod working_state;
pub mod workstream;

use std::sync::Arc;

use ibis_db::value::Object;

use crate::error::SearchError;
use crate::rows;

/// `memory` table name.
pub const TABLE_MEMORY: &str = "memory";
/// `store` marker: git-owned claim (repo is truth).
pub const STORE_GIT: &str = "git";
/// `store` marker: Surreal-only row.
pub const STORE_SURREAL: &str = "surreal";
/// `store` marker: derived row (C8) — a regenerable artefact whose source of
/// truth is the evidence graph; edits are refused (the next pass rewrites it).
pub const STORE_DERIVED: &str = "derived";

/// C8: the read-only predicate for derived observations. `store='derived'`
/// is the SoT/mutability axis extension; the kind guard keeps the marker
/// scoped to the observation engine's rows (a hand-written `derived` fact is
/// not a machine artefact and stays writable). Server-side guards use this;
/// clients receive the plain `store` marker.
pub(crate) fn is_derived_observation(memory: &Memory) -> bool {
    memory.store == STORE_DERIVED && memory.kind == "observation"
}

/// Summary length for semantic memory hits.
pub(crate) const MEMORY_SEARCH_SUMMARY_RUNES: usize = 240;

/// WQ-9: additive dynamics projection of one memory (fast weights / decay /
/// promotion state).
///
/// Built only when the query projects at least one dynamics field, so existing
/// `memory_search`/`memory_list` payloads stay byte-identical. The defaults
/// mirror the DDL (`residual_surprise=1.0`, `relevance_weight=1.0`,
/// `decay_rate=0.02`, `access_count=0`, `pinned=false`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MemoryDynamics {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub surprise_score: Option<f64>,
    #[serde(default = "default_residual_surprise")]
    pub residual_surprise: f64,
    #[serde(default)]
    pub momentum_acc: f64,
    #[serde(default = "default_relevance_weight")]
    pub relevance_weight: f64,
    #[serde(default = "default_decay_rate")]
    pub decay_rate: f64,
    #[serde(default)]
    pub access_count: i64,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub last_accessed_at: String,
    /// WQ-9 T3.1: last decay materialization anchor (falls back to
    /// `created_at` when neither this nor `last_accessed_at` is set).
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub last_decay_at: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub structural_state: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub promotion_score: Option<f64>,
}

fn default_residual_surprise() -> f64 {
    1.0
}

fn default_relevance_weight() -> f64 {
    1.0
}

fn default_decay_rate() -> f64 {
    0.02
}

impl Default for MemoryDynamics {
    fn default() -> Self {
        MemoryDynamics {
            surprise_score: None,
            residual_surprise: default_residual_surprise(),
            momentum_acc: 0.0,
            relevance_weight: default_relevance_weight(),
            decay_rate: default_decay_rate(),
            access_count: 0,
            last_accessed_at: String::new(),
            last_decay_at: String::new(),
            pinned: false,
            structural_state: String::new(),
            promotion_score: None,
        }
    }
}

/// Dynamics fields whose presence signals that the query projected the
/// dynamics block (`memory_tier` alone does not: it is exposed separately).
const DYNAMICS_ROW_FIELDS: [&str; 11] = [
    "surprise_score",
    "residual_surprise",
    "momentum_acc",
    "relevance_weight",
    "decay_rate",
    "last_accessed_at",
    "last_decay_at",
    "access_count",
    "pinned",
    "promotion_score",
    "structural_state",
];

fn numeric_or(value: &ibis_db::value::Value, default: f64) -> f64 {
    rows::numeric_float_opt(value).unwrap_or(default)
}

/// Tolerant decode of the dynamics block: `None` when no dynamics field is
/// present (legacy projections), otherwise DDL defaults + projected values.
pub(crate) fn memory_dynamics_from_row(row: &Object) -> Option<MemoryDynamics> {
    let projected = DYNAMICS_ROW_FIELDS
        .iter()
        .any(|key| !matches!(rows::field(row, key), ibis_db::value::Value::None));
    if !projected {
        return None;
    }
    let defaults = MemoryDynamics::default();
    Some(MemoryDynamics {
        surprise_score: rows::numeric_float_opt(rows::field(row, "surprise_score")),
        residual_surprise: numeric_or(
            rows::field(row, "residual_surprise"),
            defaults.residual_surprise,
        ),
        momentum_acc: numeric_or(rows::field(row, "momentum_acc"), defaults.momentum_acc),
        relevance_weight: numeric_or(
            rows::field(row, "relevance_weight"),
            defaults.relevance_weight,
        ),
        decay_rate: numeric_or(rows::field(row, "decay_rate"), defaults.decay_rate),
        access_count: rows::numeric_float_opt(rows::field(row, "access_count"))
            .map(|count| count as i64)
            .unwrap_or(defaults.access_count),
        last_accessed_at: rows::scalar_string(rows::field(row, "last_accessed_at")),
        last_decay_at: rows::scalar_string(rows::field(row, "last_decay_at")),
        pinned: matches!(
            rows::field(row, "pinned"),
            ibis_db::value::Value::Bool(true)
        ),
        structural_state: rows::scalar_string(rows::field(row, "structural_state")),
        promotion_score: rows::numeric_float_opt(rows::field(row, "promotion_score")),
    })
}

/// The API-facing representation of a typed memory.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Memory {
    pub id: String,
    pub kind: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub title: String,
    pub content: String,
    pub status: String,
    pub confidence: f64,
    pub visibility: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub owner: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub branch: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub valid_from: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub valid_until: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub created_at: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub updated_at: String,
    #[serde(default)]
    pub score: f64,
    /// Claim SoT marker: `git` (derived from `.ibis/claims/`) or `surreal`.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub store: String,
    /// `provenance.source_hash` when present (export/import dedup).
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub source_hash: String,
    /// Per-kind structured attributes (C7): `option<object> FLEXIBLE` on the
    /// memory row, projected back as plain JSON when present.
    #[serde(skip_serializing_if = "serde_json::Value::is_null", default)]
    pub details: serde_json::Value,
    /// WQ-9: `fast` | `medium` | `slow` (empty when not projected).
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub memory_tier: String,
    /// WQ-9: dynamics block; `None` when the query did not project it.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub dynamics: Option<MemoryDynamics>,
    /// WQ-9 T3.2: the retrieval path applied the dynamics weight to this row.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub decay_applied: bool,
    /// WQ-9 T4.2: top-level pin marker (`memory_list`/`memory_search`
    /// projection; absent when the surface did not project it).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub pinned: Option<bool>,
    /// WQ-9 T4.2: top-level materialized weight (`memory_list`/`memory_search`
    /// projection; absent when the surface did not project it).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub relevance_weight: Option<f64>,
    /// WQ-9 T4.2: additive spreading boost of a `memory_search` hit.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub synaptic_boost: Option<f64>,
    /// WQ-9 T4.2: the payload budget cut this list.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// WQ-9 T4.2: items dropped by the budget.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub omitted_count: usize,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

/// `memoryFromRow: tolerant decode of any projected memory row.
pub(crate) fn memory_from_row(row: &Object) -> Memory {
    Memory {
        id: rows::record_id(rows::field(row, "id")),
        kind: rows::scalar_string(rows::field(row, "kind")),
        title: rows::scalar_string(rows::field(row, "title")),
        content: rows::scalar_string(rows::field(row, "content")),
        status: rows::scalar_string(rows::field(row, "status")),
        confidence: rows::numeric_float(rows::field(row, "confidence")),
        visibility: rows::scalar_string(rows::field(row, "visibility")),
        owner: rows::scalar_string(rows::field(row, "owner")),
        tags: rows::string_slice(rows::field(row, "tags")),
        branch: rows::scalar_string(rows::field(row, "branch")),
        valid_from: rows::scalar_string(rows::field(row, "valid_from")),
        valid_until: rows::scalar_string(rows::field(row, "valid_until")),
        created_at: rows::scalar_string(rows::field(row, "created_at")),
        updated_at: rows::scalar_string(rows::field(row, "updated_at")),
        score: rows::numeric_float(rows::field(row, "score")),
        store: rows::scalar_string(rows::field(row, "store")),
        source_hash: String::new(),
        details: details::details_json_from_value(rows::field(row, "details")),
        memory_tier: rows::scalar_string(rows::field(row, "memory_tier")),
        dynamics: memory_dynamics_from_row(row),
        decay_applied: false,
        // T4.2 top-level projections are set by the surfaces that project
        // them (`memory_list`/`memory_search`); every other surface keeps the
        // pre-T4.2 payload.
        pinned: None,
        relevance_weight: None,
        synaptic_boost: None,
        truncated: false,
        omitted_count: 0,
    }
}

/// `memoriesFromRows.
pub(crate) fn memories_from_rows(rows_values: &[ibis_db::value::Value]) -> Vec<Memory> {
    rows::object_rows(rows_values)
        .iter()
        .map(|row| memory_from_row(row))
        .collect()
}

/// `nonEmptyStrings: trimmed, non-empty filter.
pub(crate) fn non_empty_strings(values: &[String]) -> Vec<String> {
    values
        .iter()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

/// `shortenMemoryContent: rune-bounded summary.
pub(crate) fn shorten_memory_content(content: &str) -> String {
    let runes: Vec<char> = content.chars().collect();
    if runes.len() <= MEMORY_SEARCH_SUMMARY_RUNES {
        return content.to_string();
    }
    runes[..MEMORY_SEARCH_SUMMARY_RUNES].iter().collect()
}

/// `firstNonEmpty.
pub(crate) fn first_non_empty(values: &[&str]) -> String {
    for value in values {
        if !value.trim().is_empty() {
            return value.trim().to_string();
        }
    }
    String::new()
}

/// Resolves a caller-supplied repo reference to its record id (WQ-13 B6).
///
/// Identity is assigned: an assigned `repo:<ulid>` (or an existing legacy
/// `repo:<slug>` row id) is canonicalized and returned verbatim. A display
/// name is **not** an identity and is rejected — callers must resolve it
/// through the store-backed resolver (`AppState::project_key`) first.
///
/// `Ok(None)` means "no repo filter" (an empty argument). The read paths map
/// the error to **no rows** (never to an unfiltered read); the write paths
/// propagate it, because a memory must belong to an assigned repo.
pub(crate) fn repo_record_id(project_name: &str) -> crate::Result<Option<String>> {
    let project_name = project_name.trim();
    if project_name.is_empty() {
        return Ok(None);
    }
    match ibis_db::ids::canonical_repo_ref(project_name) {
        Some(repo_id) => Ok(Some(repo_id)),
        None => Err(SearchError::other(format!(
            "project {project_name:?} is not a repo record id; resolve the display name before the service call"
        ))),
    }
}

// ─────────────────────────────────────────────────────────────────────────
// WQ-13 B4 — scope-union SQL
// ─────────────────────────────────────────────────────────────────────────

/// The scope/membership lifecycle predicate (D7). `deleted` is never
/// traversed; `archived` only with `include_archived`.
pub(crate) fn scope_lifecycle_sql(include_archived: bool) -> &'static str {
    if include_archived {
        "status != 'deleted'"
    } else {
        "status = 'active'"
    }
}

/// The repo lifecycle predicate (WQ-13 D7, B6.1). A `deleted` repo is never
/// visible; `archived` only with `include_archived`.
pub(crate) fn repo_lifecycle_sql(include_archived: bool) -> &'static str {
    if include_archived {
        "status != 'deleted'"
    } else {
        "status = 'active'"
    }
}

/// Gates a memory row by the status of its **owner** repo (`memory.project`).
/// A legacy row whose repo row is missing stays visible: D7 hides explicit
/// tombstones, it does not invent one. The positive `IN` + `NOT IN` pair is
/// required: SurrealDB 4 does not make a bare `NOT IN (subquery)` true for a
/// row whose record is absent from the subquery result.
fn repo_owner_visible_sql(prefix: &str, include_archived: bool) -> String {
    let status = repo_lifecycle_sql(include_archived);
    format!(
        "({prefix}project IN (SELECT VALUE id FROM repo WHERE {status}) \
         OR {prefix}project NOT IN (SELECT VALUE id FROM repo))"
    )
}

/// The queried repo's own D7 visibility: `deleted` → false always;
/// `archived` → `include_archived`; a missing row (legacy) stays visible.
async fn repo_query_visible(
    db: &dyn ibis_db::executor::Executor,
    repo_id: &str,
    include_archived: bool,
) -> crate::Result<bool> {
    let sql = format!("SELECT status FROM {repo_id} LIMIT 1;");
    let outcome = db
        .execute(&sql)
        .await
        .map_err(|e| SearchError::other(format!("repo status: {e}")))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    let objects = rows::object_rows(&rows);
    let Some(row) = objects.first() else {
        return Ok(true);
    };
    let status = rows::scalar_string(rows::field(row, "status"));
    Ok(match status.trim() {
        "deleted" => false,
        "archived" => include_archived,
        _ => true,
    })
}

/// The repo scope-union predicate (WQ-13 B4/B6.1): the repo's own memories
/// plus the memories explicitly shared into every scope the repo belongs to.
///
/// `prefix` is the field prefix of the memory row (`""` for a `memory` query,
/// `"in."` for a `derived_from` projection). The graph predicate is indexed
/// (`member_of.in` / `member_of.out`, `scope.status`) and never rides the
/// DiskANN statement — callers resolve the scope set in their own statement.
/// D7 (B6.1) adds the owner-repo lifecycle predicate: memories owned by an
/// archived repo are hidden by default and by a deleted repo always.
pub fn memory_scope_union_sql(prefix: &str, repo_id: &str, include_archived: bool) -> String {
    let status = scope_lifecycle_sql(include_archived);
    let owner = repo_owner_visible_sql(prefix, include_archived);
    format!(
        "(({prefix}project = {repo_id} OR {prefix}id IN \
         (SELECT VALUE in FROM member_of WHERE out IN \
         (SELECT VALUE out FROM member_of WHERE in = {repo_id} AND {status} \
         AND out IN (SELECT VALUE id FROM scope WHERE {status})) AND {status})) \
         AND {owner})"
    )
}

/// The one-scope predicate (WQ-13 B4/B6.1): the memories owned by the scope's
/// member repos plus the memories explicitly shared into the scope. D7 gates
/// both arms by the owner repo's status, so an archived/deleted member repo
/// never contributes rows.
pub(crate) fn memory_scope_filter_sql(
    prefix: &str,
    scope_id: &str,
    include_archived: bool,
) -> String {
    let status = scope_lifecycle_sql(include_archived);
    let owner = repo_owner_visible_sql(prefix, include_archived);
    format!(
        "(({prefix}project IN (SELECT VALUE in FROM member_of \
         WHERE out = {scope_id} AND {status}) \
         OR {prefix}id IN (SELECT VALUE in FROM member_of \
         WHERE out = {scope_id} AND {status})) AND {owner})"
    )
}

/// Resolves the `scope=` argument (name or assigned id) to one scope row.
///
/// Unknown → error; `deleted` → error always; `archived` → error unless
/// `include_archived`. An argument in the assigned-id form is an id, anything
/// else is a name.
pub(crate) async fn resolve_scope_filter(
    db: &dyn ibis_db::executor::Executor,
    raw: &str,
    include_archived: bool,
) -> crate::Result<Option<scope::Scope>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let found = if ibis_db::ids::is_scope_id(raw) {
        scope::get_scope(db, raw).await?
    } else {
        scope::find_scope_by_name(db, raw).await?
    };
    let Some(scope) = found else {
        return Err(SearchError::other(format!("scope not found: {raw:?}")));
    };
    match scope.status.as_str() {
        scope::STATUS_DELETED => {
            return Err(SearchError::other(format!(
                "scope {} is deleted; a tombstone is never a query scope",
                scope.id
            )));
        }
        scope::STATUS_ARCHIVED if !include_archived => {
            return Err(SearchError::other(format!(
                "scope {} is archived; pass include_archived=true to query it",
                scope.id
            )));
        }
        _ => {}
    }
    Ok(Some(scope))
}

/// Verifies that `scope` is reachable from `repo_id` under the same lifecycle
/// predicate. A legacy/unassigned repo id cannot be verified and errors.
pub(crate) async fn ensure_scope_reachable(
    db: &dyn ibis_db::executor::Executor,
    repo_id: &str,
    scope: &scope::Scope,
    include_archived: bool,
) -> crate::Result<()> {
    let reachable = scope::scope_ids_for_member(db, repo_id, include_archived)
        .await
        .map_err(|e| {
            SearchError::other(format!(
                "cannot verify scope {} reachability from {repo_id}: {e}",
                scope.id
            ))
        })?;
    if !reachable.iter().any(|id| id == &scope.id) {
        return Err(SearchError::other(format!(
            "scope {} is not reachable from {repo_id}",
            scope.id
        )));
    }
    Ok(())
}

/// Validates a memory record id.
pub(crate) fn require_memory_record_id(id: &str) -> crate::Result<()> {
    if !ibis_db::ids::is_safe_record_id(id) {
        return Err(crate::SearchError::other(format!(
            "invalid memory id: {id}"
        )));
    }
    let table = id.split(':').next().unwrap_or("");
    if table != TABLE_MEMORY {
        return Err(crate::SearchError::other(format!(
            "invalid memory id: {id} (expected {TABLE_MEMORY} table)"
        )));
    }
    Ok(())
}

/// `validateMemoryID.
pub(crate) fn validate_memory_id(id: &str) -> crate::Result<()> {
    require_memory_record_id(id)
}

/// `validateMemoryConfidence.
pub(crate) fn validate_memory_confidence(confidence: f64) -> crate::Result<()> {
    if !(0.0..=1.0).contains(&confidence) {
        return Err(crate::SearchError::other(format!(
            "confidence must be between 0.0 and 1.0, got {confidence}"
        )));
    }
    Ok(())
}

/// `memoryRecordKey: raw record key (`mem_...`) from a memory record id.
pub(crate) fn memory_record_key(id: &str) -> crate::Result<String> {
    require_memory_record_id(id)?;
    let key = id.strip_prefix(&format!("{TABLE_MEMORY}:")).unwrap_or(id);
    let key = key.trim_start_matches('⟨').trim_end_matches('⟩');
    Ok(key.to_string())
}

/// `firstLine: first line, rune-capped.
pub(crate) fn first_line(content: &str, max_runes: usize) -> String {
    let trimmed = content.trim();
    let line = trimmed.split('\n').next().unwrap_or("").trim();
    let runes: Vec<char> = line.chars().collect();
    if runes.len() > max_runes {
        runes[..max_runes].iter().collect()
    } else {
        line.to_string()
    }
}

/// `containsString.
pub(crate) fn contains_string(values: &[String], want: &str) -> bool {
    values.iter().any(|v| v == want)
}

/// Bound-variable pairs (F-002): SQL fragments may carry named placeholders
/// whose values ride the `Vars` map.
pub(crate) type Bindings = Vec<(String, ibis_db::value::Value)>;

pub(crate) fn bind(pairs: Bindings) -> ibis_db::executor::Vars {
    pairs.into_iter().collect()
}

/// `memoryVisibilityFilter: the visibility predicate for memory reads.
/// Actor names are user-controlled → bound as `$actor` (F-002).
pub(crate) fn memory_visibility_filter(
    visibility: &str,
    actor: &str,
) -> crate::Result<(String, Bindings)> {
    let actor = actor.trim();
    match visibility.trim().to_lowercase().as_str() {
        "team" => Ok(("visibility = 'team'".to_string(), Vec::new())),
        "personal" => Ok((
            "visibility = 'personal' AND owner = $actor".to_string(),
            vec![("actor".into(), ibis_db::value::Value::from_t(actor))],
        )),
        "" | "all" => {
            if actor.is_empty() {
                Ok(("visibility = 'team'".to_string(), Vec::new()))
            } else {
                Ok((
                    "(visibility = 'team' OR (visibility = 'personal' AND owner = $actor))"
                        .to_string(),
                    vec![("actor".into(), ibis_db::value::Value::from_t(actor))],
                ))
            }
        }
        other => Err(crate::SearchError::other(format!(
            "visibility must be team, personal, or all, got {other:?}"
        ))),
    }
}

/// `quotedList → bound kind filter (F-002: values bind as `$kinds`).
pub(crate) fn kinds_filter(values: &[String]) -> Option<(String, Bindings)> {
    let clean = non_empty_strings(values);
    if clean.is_empty() {
        return None;
    }
    Some((
        "kind IN $kinds".to_string(),
        vec![(
            "kinds".into(),
            ibis_db::value::Value::from_t(
                clean
                    .iter()
                    .map(|k| ibis_db::value::Value::from_t(k.as_str()))
                    .collect::<Vec<ibis_db::value::Value>>(),
            ),
        )],
    ))
}

/// `tags CONTAINSANY [...] → bound `$tags`.
pub(crate) fn tags_filter(values: &[String]) -> Option<(String, Bindings)> {
    let clean = non_empty_strings(values);
    if clean.is_empty() {
        return None;
    }
    Some((
        "tags CONTAINSANY $tags".to_string(),
        vec![(
            "tags".into(),
            ibis_db::value::Value::from_t(
                clean
                    .iter()
                    .map(|t| ibis_db::value::Value::from_t(t.as_str()))
                    .collect::<Vec<ibis_db::value::Value>>(),
            ),
        )],
    ))
}

/// A sparse memory patch. `None` fields remain
/// unchanged.
#[derive(Debug, Clone, Default)]
pub struct MemoryUpdateParams {
    pub id: String,
    pub content: Option<String>,
    pub title: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub confidence: Option<f64>,
    pub tags: Option<Vec<String>>,
    pub visibility: Option<String>,
    pub valid_until: Option<String>,
    /// C7: patch the structured details (merge semantics; a `null` value
    /// clears that key). Validated against the memory's current kind.
    pub details: Option<serde_json::Value>,
    /// WQ-9 T4.1: explicit pin override (invariants stay pinned).
    pub pinned: Option<bool>,
    /// WQ-9 T4.1: explicit tier (`fast|medium|slow`).
    pub tier: Option<String>,
    /// WQ-9 T4.1: explicit decay rate (non-negative).
    pub decay_rate: Option<f64>,
    pub actor: String,
}

/// Semantic-search and metadata filters.
#[derive(Debug, Clone, Default)]
pub struct MemorySearchParams {
    pub project_name: String,
    pub query: String,
    pub kinds: Vec<String>,
    pub status: String,
    pub visibility: String,
    pub tags: Vec<String>,
    /// C7: scalar equality filters on `details.<key>` (e.g. `scope=billing`).
    pub details: serde_json::Map<String, serde_json::Value>,
    /// WQ-12 T1.3: `default` (hide pending) | `pending` | `accepted` | `all`.
    /// An explicit `details.review` filter wins over this knob.
    pub review: String,
    pub limit: usize,
    pub actor: String,
    /// WQ-9 T4.2: optional session identity for the access log
    /// (`load_session_context` passes its `session_id`; direct searches leave
    /// it empty).
    pub session_key: String,
    /// WQ-9 T4.2: optional tier filter (`fast|medium|slow`).
    pub tiers: Vec<String>,
    /// WQ-9 T4.2: optional materialized-weight floor (`relevance_weight >=`).
    pub min_weight: Option<f64>,
    /// WQ-9 T4.2: `Some(false)` strips the dynamics block from the payload;
    /// `None` keeps the T3.2 behavior (present when the row projected it).
    pub include_dynamics: Option<bool>,
    /// WQ-9 T4.2: the session assembler applies its own budget and must not
    /// let the inner search truncate first.
    pub skip_budget: bool,
    /// WQ-13 B4: optional first-class scope filter (name or `scope:<ulid>`).
    /// With `project_name` the scope must be reachable from the repo.
    pub scope: String,
    /// WQ-13 B4: traverse archived scopes/memberships (never deleted).
    /// Scope lifecycle only: `memory.status` stays governed by `status`.
    pub include_archived: bool,
}

/// Metadata filters for browsing without an embedding provider
///
#[derive(Debug, Clone, Default)]
pub struct MemoryListParams {
    pub project_name: String,
    pub kinds: Vec<String>,
    pub status: String,
    pub visibility: String,
    /// C8 §4.10: optional store filter (`git` | `derived` | `all`, default
    /// `all`). `surreal` is not a filter value because legacy rows carry
    /// `store = NONE`.
    pub store: String,
    /// Optional workstream (name or id): only memories linked through the
    /// `part_of_workstream` edge (`in` = memory, `out` = workstream).
    pub workstream: String,
    /// WQ-12 T1.3: `default` (hide pending) | `pending` | `accepted` | `all`.
    pub review: String,
    pub limit: usize,
    pub actor: String,
    /// WQ-9 T4.2: optional tier filter (`fast|medium|slow`).
    pub tiers: Vec<String>,
    /// WQ-13 B4: optional first-class scope filter (name or `scope:<ulid>`).
    /// With `project_name` the scope must be reachable from the repo.
    pub scope: String,
    /// WQ-13 B4: traverse archived scopes/memberships (never deleted).
    /// Scope lifecycle only: `memory.status` stays governed by `status`.
    pub include_archived: bool,
}

/// WQ-12 T1.3: the human review action on a pending memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewAction {
    Accept,
    Archive,
}

impl ReviewAction {
    /// Parses the tool value (`accept` | `archive`).
    pub fn parse(value: &str) -> Option<ReviewAction> {
        match value.trim().to_ascii_lowercase().as_str() {
            "accept" => Some(ReviewAction::Accept),
            "archive" => Some(ReviewAction::Archive),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            ReviewAction::Accept => "accept",
            ReviewAction::Archive => "archive",
        }
    }
}

/// One reviewed memory (idempotent outcome: `changed=false` on a replay).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct MemoryReviewOutcome {
    pub id: String,
    pub action: String,
    pub changed: bool,
    pub review: String,
    pub status: String,
    /// Post-write structured evidence count (`details.evidence_json` and
    /// `details.evidence`, whichever form carries more).
    #[serde(default)]
    pub evidence_count: usize,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub note: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub reviewed_by: String,
}

/// Evidence-gated promotion input (`memory_promote`).
#[derive(Debug, Clone, Default)]
pub struct MemoryPromoteParams {
    pub id: String,
    /// Optional confidence override (must still meet the D1 floor).
    pub confidence: Option<f64>,
    /// Human statement; qualifies decision/rule/constraint without a citation.
    pub reason: String,
    /// Human-supplied evidence reference. Appended (redacted, deduped,
    /// bounded) to `details.evidence` / `details.evidence_json` and kept as
    /// `details.review_evidence` for compatibility.
    pub evidence: String,
    pub actor: String,
}

/// Promotion outcome; `changed=false` when the row was already accepted.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct MemoryPromoteOutcome {
    pub id: String,
    pub changed: bool,
    pub review: String,
    pub status: String,
    pub confidence: f64,
    #[serde(default)]
    pub evidence_count: usize,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub reviewed_by: String,
}

/// Short workstream projection.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Workstream {
    pub id: String,
    pub name: String,
    pub status: String,
}

/// A memory plus its graph context.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct MemoryExpansion {
    pub memory: Memory,
    pub supersedes_chain: Vec<Memory>,
    pub derived_from: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub workstream: Option<Workstream>,
    /// WQ-9 T4.2: the budget cut the supersession lineage (`memory_expand`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub omitted_count: usize,
    /// WQ-9 T4.2 residual 2: the main memory body was head/tail cut.
    #[serde(default, skip_serializing_if = "is_false")]
    pub main_truncated: bool,
    /// Pre-cut estimated tokens of the main body; 0 (skipped) when the body
    /// was not cut.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub main_original_tokens: usize,
}

impl crate::search::SearchService {
    /// Applies a sparse patch without changing the memory identity
    /// Content-bearing values bind (F-002).
    pub async fn update_memory(
        &self,
        actor_ctx: &crate::ActorContext,
        params: MemoryUpdateParams,
    ) -> crate::Result<()> {
        let db = self.require_db()?;
        require_memory_record_id(&params.id)?;
        let memory = self.memory_for_governance(&params.id).await?;
        if is_derived_observation(&memory) {
            return Err(crate::SearchError::other(format!(
                "observation {} is derived from its evidence; edit the source memories and let the next pass regenerate it",
                memory.id
            )));
        }
        if memory.store == STORE_GIT
            && (params.content.is_some()
                || params.title.is_some()
                || params.kind.is_some()
                || params.visibility.is_some())
        {
            return Err(crate::SearchError::other(format!(
                "git-owned claim {} is immutable via the database (repo is SoT); supersede it with a new committed claim in .ibis/claims/",
                memory.id
            )));
        }
        authorize_memory_mutation(&memory, &mutation_actor(actor_ctx, &memory, &params.actor))?;
        if let Some(confidence) = params.confidence {
            validate_memory_confidence(confidence)?;
        }

        let mut bindings: Bindings = Vec::new();
        let mut sets: Vec<String> = vec!["updated_at = time::now()".to_string()];
        // C7: details patch — validated against the memory's CURRENT kind;
        // keys merge into the object, a null value clears that key.
        if let Some(details) = &params.details {
            if !details.is_null() {
                if let Err(msg) = details::validate_memory_details(&memory.kind, details) {
                    match self.schema_enforcement {
                        details::SchemaEnforcement::Strict => {
                            return Err(SearchError::other(format!(
                                "memory_update details: {msg}"
                            )));
                        }
                        details::SchemaEnforcement::Warn => {
                            tracing::warn!("memory_update details: {msg}");
                        }
                    }
                }
                let fields = details::details_fields_including_null(details)
                    .map_err(|e| SearchError::other(format!("memory_update details: {e}")))?;
                for (idx, (path, value)) in fields.into_iter().enumerate() {
                    if matches!(value, ibis_db::value::Value::None) {
                        sets.push(format!("details.{path} = NONE"));
                        continue;
                    }
                    let var = format!("det_{idx}");
                    bindings.push((var.clone(), value));
                    sets.push(format!("details.{path} = ${var}"));
                }
            }
        }
        if let Some(content) = &params.content {
            bindings.push((
                "content".into(),
                ibis_db::value::Value::from_t(content.as_str()),
            ));
            sets.push("content = $content".to_string());
            let embedding = self.memory_embedding(content, None).await?;
            bindings.push((
                "embedding".into(),
                crate::commit_meaning::f64_vec_value(&embedding),
            ));
            sets.push("embedding = $embedding".to_string());
        }
        if let Some(title) = &params.title {
            bindings.push((
                "title".into(),
                ibis_db::value::Value::from_t(title.as_str()),
            ));
            sets.push("title = $title".to_string());
        }
        if let Some(kind) = &params.kind {
            bindings.push(("kind".into(), ibis_db::value::Value::from_t(kind.as_str())));
            sets.push("kind = $kind".to_string());
        }
        if let Some(status) = &params.status {
            bindings.push((
                "status".into(),
                ibis_db::value::Value::from_t(status.as_str()),
            ));
            sets.push("status = $status".to_string());
        }
        if let Some(confidence) = params.confidence {
            bindings.push((
                "confidence".into(),
                ibis_db::value::Value::from_t(confidence),
            ));
            sets.push("confidence = $confidence".to_string());
        }
        // WQ-9 T4.1: explicit tier/pin/decay knobs. Invariants (rules,
        // constraints, git-owned claims) may not be downgraded or unpinned;
        // a kind change that makes the row an invariant stamps slow+pinned.
        let effective_kind = params.kind.as_deref().unwrap_or(&memory.kind);
        let critical_gotcha = effective_kind.trim().eq_ignore_ascii_case("gotcha")
            && memory
                .details
                .get("severity")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|severity| severity.trim().eq_ignore_ascii_case("critical"));
        let invariant = matches!(
            effective_kind.trim().to_lowercase().as_str(),
            "rule" | "constraint"
        ) || memory.store == STORE_GIT
            || critical_gotcha;
        if let Some(pinned) = params.pinned {
            if invariant && !pinned {
                return Err(SearchError::other(
                    "rules, constraints, critical gotchas and git-owned claims are pinned by invariant; pinned=false is not allowed",
                ));
            }
            bindings.push(("pinned".into(), ibis_db::value::Value::from_t(pinned)));
            sets.push("pinned = $pinned".to_string());
        } else if invariant && !memory.dynamics.as_ref().is_some_and(|d| d.pinned) {
            sets.push("pinned = true".to_string());
        }
        if let Some(tier) = &params.tier {
            let tier = match tier.trim().to_lowercase().as_str() {
                "fast" => ibis_db::tables::MemoryTier::Fast,
                "medium" => ibis_db::tables::MemoryTier::Medium,
                "slow" => ibis_db::tables::MemoryTier::Slow,
                other => {
                    return Err(SearchError::other(format!(
                        "memory tier must be fast, medium or slow, got {other:?}"
                    )))
                }
            };
            if invariant && tier != ibis_db::tables::MemoryTier::Slow {
                return Err(SearchError::other(
                    "rules, constraints and git-owned claims are slow invariants; their tier cannot be overridden",
                ));
            }
            bindings.push((
                "memory_tier".into(),
                ibis_db::value::Value::from_t(tier.as_str()),
            ));
            sets.push("memory_tier = $memory_tier".to_string());
            if params.decay_rate.is_none() {
                bindings.push((
                    "decay_rate".into(),
                    ibis_db::value::Value::from_t(crate::memory::dynamics::default_decay_rate(
                        tier,
                    )),
                ));
                sets.push("decay_rate = $decay_rate".to_string());
            }
        } else if invariant && memory.memory_tier != "slow" {
            // A kind/store change made this row an invariant: slow + the
            // slow default rate, unless the caller set an explicit rate.
            sets.push("memory_tier = 'slow'".to_string());
            if params.decay_rate.is_none() {
                bindings.push((
                    "decay_rate".into(),
                    ibis_db::value::Value::from_t(crate::memory::dynamics::default_decay_rate(
                        ibis_db::tables::MemoryTier::Slow,
                    )),
                ));
                sets.push("decay_rate = $decay_rate".to_string());
            }
        }
        if let Some(decay_rate) = params.decay_rate {
            if !decay_rate.is_finite() || decay_rate < 0.0 {
                return Err(SearchError::other(
                    "memory decay_rate must be a finite non-negative number",
                ));
            }
            bindings.push((
                "decay_rate".into(),
                ibis_db::value::Value::from_t(decay_rate),
            ));
            sets.push("decay_rate = $decay_rate".to_string());
        }
        if let Some(tags) = &params.tags {
            bindings.push((
                "tags".into(),
                ibis_db::value::Value::from_t(
                    tags.iter()
                        .map(|t| ibis_db::value::Value::from_t(t.as_str()))
                        .collect::<Vec<ibis_db::value::Value>>(),
                ),
            ));
            sets.push("tags = $tags".to_string());
        }
        if let Some(visibility) = &params.visibility {
            bindings.push((
                "visibility".into(),
                ibis_db::value::Value::from_t(visibility.as_str()),
            ));
            sets.push("visibility = $visibility".to_string());
        }
        if let Some(valid_until) = &params.valid_until {
            let value = valid_until.trim();
            if value.is_empty() {
                sets.push("valid_until = NONE".to_string());
            } else {
                bindings.push(("valid_until".into(), ibis_db::value::Value::from_t(value)));
                sets.push("valid_until = type::datetime($valid_until)".to_string());
            }
        }

        let sql = format!("UPDATE {} SET {};", params.id, sets.join(", "));
        if bindings.is_empty() {
            db.execute(&sql)
                .await
                .map_err(|e| SearchError::other(format!("update memory: {e}")))?;
        } else {
            db.smart_query(&sql, bind(bindings))
                .await
                .map_err(|e| SearchError::other(format!("update memory: {e}")))?;
        }
        Ok(())
    }

    /// Loads one memory row for governance checks.
    pub(crate) async fn memory_for_governance(&self, id: &str) -> crate::Result<Memory> {
        require_memory_record_id(id)?;
        let db = self.require_db()?;
        let sql = format!("SELECT * FROM {id};");
        let outcome = db
            .execute(&sql)
            .await
            .map_err(|e| SearchError::other(format!("load memory governance: {e}")))?;
        let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
        let memories = memories_from_rows(&rows_values);
        memories
            .into_iter()
            .next()
            .ok_or_else(|| SearchError::other(format!("memory {id} not found")))
    }

    /// WQ-12 T1.3: the human review action (accept/archive). Review is a
    /// governance action on `details.review`/`status`, never a content edit:
    /// it requires a trusted local actor but deliberately bypasses the
    /// owner-only content guard so a reviewer can promote a memory the
    /// extractor owns. Idempotent: replaying the same action returns
    /// `changed=false`.
    ///
    /// WQ-12 F5: an `accept` with evidence also appends the (redacted,
    /// deduped, bounded) human reference to the structured `details.evidence`
    /// and `details.evidence_json` arrays; `archive` never does. The legacy
    /// `details.review_evidence` keeps the last human reference.
    #[allow(clippy::too_many_arguments)]
    pub async fn review_memory(
        &self,
        actor_ctx: &crate::ActorContext,
        id: &str,
        action: ReviewAction,
        note: &str,
        evidence: &str,
        confidence: Option<f64>,
        actor: &str,
    ) -> crate::Result<MemoryReviewOutcome> {
        require_memory_record_id(id)?;
        let db = self.require_db()?;
        let memory = self.memory_for_governance(id).await?;
        if is_derived_observation(&memory) {
            return Err(SearchError::other(format!(
                "observation {} is derived from its evidence; review the source memories",
                memory.id
            )));
        }
        if memory.store == STORE_GIT {
            return Err(SearchError::other(format!(
                "git-owned claim {} is governed by the repository; edit .ibis/claims/ in a commit",
                memory.id
            )));
        }
        let reviewer = if memory.visibility == "personal" {
            let trusted = actor_ctx.resolve_trusted_actor(actor);
            if trusted.is_empty() {
                return Err(SearchError::other(
                    "personal memory review requires a trusted local actor",
                ));
            }
            trusted
        } else {
            if actor_ctx.actor_is_remote_untrusted() {
                return Err(SearchError::other(
                    "memory review requires a trusted local actor",
                ));
            }
            actor_ctx.resolve_actor(actor)
        };
        if let Some(value) = confidence {
            validate_memory_confidence(value)?;
        }

        let (target_review, target_status) = match action {
            ReviewAction::Accept => (details::REVIEW_ACCEPTED, "current"),
            ReviewAction::Archive => (details::REVIEW_REJECTED, "archived"),
        };
        let current_review = details::review_state(&memory.details).to_ascii_lowercase();
        if action == ReviewAction::Accept && memory.status != "current" {
            return Err(SearchError::other(format!(
                "memory {} is {}; only a current memory can be accepted",
                memory.id, memory.status
            )));
        }
        // WQ-12 F5: human evidence is untrusted input. Redact before it reaches
        // any stored field (review_evidence included); redaction is idempotent
        // so the helper can safely run again on the sanitized text. Archive
        // never records evidence, so it does not even redact the ignored input.
        let reviewed_at = chrono::Utc::now().to_rfc3339();
        let stored_evidence = if action == ReviewAction::Accept {
            let redacted = redaction::redact_secrets(evidence.trim());
            if redacted.leaked() {
                tracing::warn!(
                    target: "memory_review_redaction",
                    memory = %memory.id,
                    kinds = ?redacted.kinds,
                    "redacted secrets from human review evidence"
                );
            }
            redacted.text.trim().to_string()
        } else {
            String::new()
        };
        // The structured arrays are the source of truth for the evidence
        // count; `details.review_evidence` stays as the last human reference
        // for backward compatibility. Archive never appends evidence.
        let mut updated_details = memory.details.clone();
        let appended = action == ReviewAction::Accept
            && !stored_evidence.is_empty()
            && details::append_review_evidence(
                &mut updated_details,
                &stored_evidence,
                &reviewed_at,
            );
        let review_changed = current_review != target_review || memory.status != target_status;
        let changed = review_changed || appended;
        let evidence_count = details::evidence_count(&updated_details);
        if !changed {
            return Ok(MemoryReviewOutcome {
                id: memory.id,
                action: action.as_str().to_string(),
                changed: false,
                review: target_review.to_string(),
                status: memory.status,
                evidence_count,
                note: note.trim().to_string(),
                reviewed_by: reviewer,
            });
        }

        let mut sets = vec![
            "details.review = $review".to_string(),
            "details.reviewed_by = $reviewer".to_string(),
            "details.reviewed_at = $reviewed_at".to_string(),
            "status = $status".to_string(),
            "updated_at = time::now()".to_string(),
        ];
        let mut bindings: Bindings = vec![
            (
                "review".into(),
                ibis_db::value::Value::from_t(target_review),
            ),
            (
                "reviewer".into(),
                ibis_db::value::Value::from_t(reviewer.as_str()),
            ),
            (
                "reviewed_at".into(),
                ibis_db::value::Value::from_t(reviewed_at.as_str()),
            ),
            (
                "status".into(),
                ibis_db::value::Value::from_t(target_status),
            ),
        ];
        if !note.trim().is_empty() {
            sets.push("details.review_note = $note".to_string());
            bindings.push(("note".into(), ibis_db::value::Value::from_t(note.trim())));
        }
        if action == ReviewAction::Accept && !stored_evidence.is_empty() {
            sets.push("details.review_evidence = $evidence".to_string());
            bindings.push((
                "evidence".into(),
                ibis_db::value::Value::from_t(stored_evidence.as_str()),
            ));
        }
        if appended {
            if let Some(value) = details::json_to_surreal_value(&updated_details["evidence"]) {
                bindings.push(("evidence_list".into(), value));
                sets.push("details.evidence = $evidence_list".to_string());
            }
            if let Some(value) = details::json_to_surreal_value(&updated_details["evidence_json"]) {
                bindings.push(("evidence_json".into(), value));
                sets.push("details.evidence_json = $evidence_json".to_string());
            }
        }
        if let Some(value) = confidence {
            sets.push("confidence = $confidence".to_string());
            bindings.push(("confidence".into(), ibis_db::value::Value::from_t(value)));
        }
        let sql = format!("UPDATE {id} SET {};", sets.join(", "));
        db.smart_query(&sql, bind(bindings))
            .await
            .map_err(|e| SearchError::other(format!("review memory: {e}")))?;
        Ok(MemoryReviewOutcome {
            id: memory.id,
            action: action.as_str().to_string(),
            changed: true,
            review: target_review.to_string(),
            status: target_status.to_string(),
            evidence_count,
            note: note.trim().to_string(),
            reviewed_by: reviewer,
        })
    }

    /// WQ-12 T1.3: evidence-gated promotion (D1). A `decision`/`rule`/
    /// `constraint` may qualify through an explicit human statement; a
    /// `fix`/`gotcha` always needs evidence. The confidence floor is the
    /// shared [`details::REVIEW_CONFIDENCE_FLOOR`]. Never deletes or
    /// supersedes anything.
    pub async fn promote_memory(
        &self,
        actor_ctx: &crate::ActorContext,
        params: MemoryPromoteParams,
    ) -> crate::Result<MemoryPromoteOutcome> {
        require_memory_record_id(&params.id)?;
        let memory = self.memory_for_governance(&params.id).await?;
        if memory.status != "current" {
            return Err(SearchError::other(format!(
                "memory {} is {}; only a current memory can be promoted",
                memory.id, memory.status
            )));
        }
        if details::review_state(&memory.details).eq_ignore_ascii_case(details::REVIEW_ACCEPTED) {
            // WQ-12 F5: an already-accepted row can still receive a NEW human
            // evidence reference. Route it through the same writer as
            // `memory_review accept`; confidence is deliberately left
            // untouched (None) so this path never re-validates or changes it.
            // Empty or repeated evidence stays the historical no-op.
            if params.evidence.trim().is_empty() {
                return Ok(MemoryPromoteOutcome {
                    id: memory.id,
                    changed: false,
                    review: details::REVIEW_ACCEPTED.to_string(),
                    status: memory.status,
                    confidence: memory.confidence,
                    evidence_count: details::evidence_count(&memory.details),
                    reviewed_by: String::new(),
                });
            }
            let outcome = self
                .review_memory(
                    actor_ctx,
                    &memory.id,
                    ReviewAction::Accept,
                    params.reason.trim(),
                    &params.evidence,
                    None,
                    &params.actor,
                )
                .await?;
            return Ok(MemoryPromoteOutcome {
                id: outcome.id,
                changed: outcome.changed,
                review: outcome.review,
                status: outcome.status,
                confidence: memory.confidence,
                evidence_count: outcome.evidence_count,
                reviewed_by: outcome.reviewed_by,
            });
        }
        let confidence = params.confidence.unwrap_or(memory.confidence);
        validate_memory_confidence(confidence)?;
        if confidence < details::REVIEW_CONFIDENCE_FLOOR {
            return Err(SearchError::other(format!(
                "promotion requires confidence >= {} (memory has {confidence}); provide a higher confidence only with evidence",
                details::REVIEW_CONFIDENCE_FLOOR
            )));
        }
        let evidence_count = details::evidence_count(&memory.details);
        let has_evidence = evidence_count > 0 || !params.evidence.trim().is_empty();
        let statement_kind = matches!(memory.kind.as_str(), "decision" | "rule" | "constraint");
        let has_statement = !params.reason.trim().is_empty();
        if !has_evidence && !(statement_kind && has_statement) {
            return Err(SearchError::other(format!(
                "promotion of {} {} requires evidence{}; add evidence or use memory_review(action=accept) after a human check",
                memory.kind,
                memory.id,
                if statement_kind {
                    " or an explicit reason"
                } else {
                    ""
                }
            )));
        }
        let note = if params.reason.trim().is_empty() {
            "promoted: evidence-backed".to_string()
        } else {
            params.reason.trim().to_string()
        };
        let outcome = self
            .review_memory(
                actor_ctx,
                &memory.id,
                ReviewAction::Accept,
                &note,
                &params.evidence,
                Some(confidence),
                &params.actor,
            )
            .await?;
        Ok(MemoryPromoteOutcome {
            id: outcome.id,
            changed: outcome.changed,
            review: outcome.review,
            status: outcome.status,
            confidence,
            evidence_count: outcome.evidence_count,
            reviewed_by: outcome.reviewed_by,
        })
    }

    /// Archives a memory while retaining its history and graph edges
    ///
    pub async fn delete_memory(
        &self,
        actor_ctx: &crate::ActorContext,
        id: &str,
        explicit_actor: &str,
    ) -> crate::Result<()> {
        let db = self.require_db()?;
        require_memory_record_id(id)?;
        let memory = self.memory_for_governance(id).await?;
        if is_derived_observation(&memory) {
            return Err(SearchError::other(format!(
                "observation {} is derived from its evidence and cannot be archived (the next pass would resurrect it); edit the source memories, or hard-delete it as a trusted local actor",
                memory.id
            )));
        }
        if memory.store == STORE_GIT {
            let key = memory_record_key(&memory.id).unwrap_or_else(|_| memory.id.clone());
            return Err(SearchError::other(format!(
                "git-owned claim {} can only be withdrawn by deleting .ibis/claims/{}.md in a commit (repo is SoT)",
                memory.id, key
            )));
        }
        authorize_memory_mutation(&memory, &mutation_actor(actor_ctx, &memory, explicit_actor))?;
        let sql = format!("UPDATE {id} SET status = 'archived', updated_at = time::now();");
        db.execute(&sql)
            .await
            .map_err(|e| SearchError::other(format!("archive memory: {e}")))?;
        Ok(())
    }

    /// `MemoryDelete: soft deletion archives; hard deletion removes the
    /// record and all of its graph edges.
    pub async fn memory_delete(
        &self,
        actor_ctx: &crate::ActorContext,
        id: &str,
        hard: bool,
        actor: &str,
    ) -> crate::Result<String> {
        if !hard {
            self.delete_memory(actor_ctx, id, actor).await?;
            return Ok("archived".to_string());
        }
        let db = self.require_db()?;
        require_memory_record_id(id)?;
        let memory = self.memory_for_governance(id).await?;
        if memory.store == STORE_GIT {
            return Err(SearchError::other(format!(
                "git-owned claim {} can only be withdrawn by deleting .ibis/claims/ in a commit (repo is SoT)",
                memory.id
            )));
        }
        let resolved_actor = mutation_actor(actor_ctx, &memory, actor);
        if is_derived_observation(&memory) {
            // C8 §4.6: a derived observation is a regenerable artefact — hard
            // deletion is the maintenance escape hatch, available only to a
            // trusted local actor (never remote/untrusted, never anonymous).
            let trusted = actor_ctx.resolve_trusted_actor(actor);
            if trusted.is_empty() || actor_ctx.actor_is_remote_untrusted() {
                return Err(SearchError::other(format!(
                    "observation {} is derived from its evidence; hard delete requires a trusted local actor",
                    memory.id
                )));
            }
            tracing::warn!(
                target: "observation_manual_delete",
                observation = %memory.id,
                actor = %trusted,
                "derived observation hard-deleted manually; the next observation pass may regenerate it"
            );
        } else if memory.owner.trim() != resolved_actor {
            return Err(SearchError::other(format!(
                "hard delete requires owner {:?}; resolved actor is {:?}",
                memory.owner, resolved_actor
            )));
        }
        let sql = format!(
            "BEGIN TRANSACTION;\nDELETE {ES_SUPERSEDES} WHERE in = {id} OR out = {id};\nDELETE {ES_DERIVED_FROM} WHERE in = {id};\nDELETE {ES_PART_OF_WORKSTREAM} WHERE in = {id};\nDELETE {id};\nCOMMIT TRANSACTION;"
        );
        db.execute(&sql)
            .await
            .map_err(|e| SearchError::other(format!("delete memory: {e}")))?;
        Ok("deleted".to_string())
    }

    /// Full memory rows ordered by most recent update.
    pub async fn list_memories(
        &self,
        actor_ctx: &crate::ActorContext,
        params: MemoryListParams,
    ) -> crate::Result<Vec<Memory>> {
        let t0 = std::time::Instant::now();
        let db = self.require_db()?;
        // WQ-12 T1.3: default browse hides pending rows; `review=pending` is
        // the review queue and `review=all` the explicit unfiltered browse.
        let review_filter = details::ReviewFilter::parse(&params.review)
            .map_err(|e| SearchError::other(format!("memory_list: {e}")))?;
        let mut limit = params.limit;
        if limit == 0 {
            limit = 100;
        }
        limit = limit.min(1000);
        let actor = actor_ctx.resolve_trusted_actor(&params.actor);
        let (vis_filter, mut bindings) = memory_visibility_filter(&params.visibility, &actor)?;
        let mut where_parts = vec![vis_filter];
        // WQ-13 B4: the repo filter is the scope union (own memories + shared
        // memories into the repo's active scopes); the one-scope filter is the
        // scope's own memories + memories shared into it.
        let project = params.project_name.trim();
        // WQ-13 B6: a display name is not an identity; it selects no rows
        // (never an unfiltered browse). With `scope=` the reachability cannot
        // be verified, so the call errors instead of hiding the mismatch.
        let project_repo_id = match repo_record_id(project) {
            Ok(id) => id,
            Err(_) if params.scope.trim().is_empty() => return Ok(Vec::new()),
            Err(err) => {
                return Err(SearchError::other(format!(
                    "cannot verify scope reachability: {err}"
                )))
            }
        };
        // WQ-13 D7 (B6.1): the queried repo's own lifecycle gates the whole
        // result. A tombstone is always empty; an archive only surfaces with
        // `include_archived=true`.
        if let Some(repo_id) = &project_repo_id {
            if !repo_query_visible(db.as_ref(), repo_id, params.include_archived).await? {
                return Ok(Vec::new());
            }
        }
        let scope_filter =
            resolve_scope_filter(db.as_ref(), &params.scope, params.include_archived).await?;
        if let (Some(repo_id), Some(scope)) = (&project_repo_id, &scope_filter) {
            ensure_scope_reachable(db.as_ref(), repo_id, scope, params.include_archived).await?;
        }
        if let Some(repo_id) = &project_repo_id {
            where_parts.push(memory_scope_union_sql("", repo_id, params.include_archived));
        }
        if let Some(scope) = &scope_filter {
            where_parts.push(memory_scope_filter_sql(
                "",
                &scope.id,
                params.include_archived,
            ));
        }
        if let Some(predicate) = review_filter.sql() {
            where_parts.push(predicate.to_string());
        }
        if let Some((filter, more)) = kinds_filter(&params.kinds) {
            where_parts.push(filter);
            bindings.extend(more);
        }
        let status = params.status.trim();
        if !status.is_empty() && !temporal::memory_status_is_all(status) {
            let (filter, more) = temporal::memory_status_filter_sql(status);
            where_parts.push(filter);
            bindings.extend(more);
        }
        // C8 §4.10: optional store filter (`git` | `derived` | `all`). The
        // explicit `derived` value is how browse surfaces the machine-derived
        // observations; `all` keeps the historical unfiltered browse.
        let store = params.store.trim().to_lowercase();
        match store.as_str() {
            "" | "all" => {}
            "git" => where_parts.push(format!("store = '{STORE_GIT}'")),
            "derived" => where_parts.push(format!("store = '{STORE_DERIVED}'")),
            other => {
                return Err(SearchError::other(format!(
                    "store must be git, derived, or all, got {other:?}"
                )));
            }
        }
        // F4 §A.3: the optional workstream filter resolves the argument
        // (name or id) to a validated record id and selects memories
        // through the `part_of_workstream` edge (`in` = memory, `out` =
        // workstream); the resolved id is identifier-safe to interpolate.
        // `SELECT VALUE in` (not `SELECT in`): the subquery must project raw
        // record ids or the outer `id IN [...]` compares records to objects
        // and matches nothing (verified against SurrealDB 3.3.5).
        let workstream = params.workstream.trim();
        if !workstream.is_empty() {
            let workstream_id = self.resolve_workstream_id(workstream).await?;
            where_parts.push(format!(
                "id IN (SELECT VALUE in FROM {ES_PART_OF_WORKSTREAM} WHERE out = {workstream_id})"
            ));
        }
        // WQ-9 T4.2: optional tier filter (whitelist, no interpolation).
        if !params.tiers.is_empty() {
            let mut tiers: Vec<ibis_db::value::Value> = Vec::with_capacity(params.tiers.len());
            for tier in &params.tiers {
                let tier = tier.trim().to_lowercase();
                if !matches!(tier.as_str(), "fast" | "medium" | "slow") {
                    return Err(SearchError::other(format!(
                        "memory tier filter must be fast, medium or slow, got {tier:?}"
                    )));
                }
                tiers.push(ibis_db::value::Value::from_t(tier));
            }
            bindings.push(("tiers".into(), ibis_db::value::Value::from_t(tiers)));
            where_parts.push("memory_tier IN $tiers".to_string());
        }
        // The `store` marker rides the browse projection (F4 §A.4): the
        // VSIX curation menu pre-disables git-owned claims ("repo is SoT"),
        // which are indistinguishable otherwise — the field is already on
        // the `Memory` model and every other mutating surface re-reads it.
        // WQ-9 T4.2 adds the tier/pin/weight projection only in enforce mode,
        // so off/shadow browse payloads stay byte-identical.
        let dynamics_projection = if self.dynamics.is_enforce() {
            ", memory_tier, pinned, relevance_weight"
        } else {
            ""
        };
        let sql = format!(
            "SELECT id, kind, title, content, status, confidence, visibility, owner, tags, branch, valid_from, valid_until, created_at, updated_at, store, details{dynamics_projection} FROM memory WHERE {} ORDER BY updated_at DESC LIMIT {limit};",
            where_parts.join(" AND ")
        );
        let outcome = db
            .smart_query(&sql, bind(bindings))
            .await
            .map_err(|e| SearchError::other(format!("list memories: {e}")))?;
        let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
        let mut memories = memories_from_rows(&rows_values);
        memories.retain(|mem| review_filter.keeps(&mem.details));
        if self.dynamics.is_enforce() {
            for memory in &mut memories {
                // `memory_list` projects only the top-level dynamics fields;
                // the defaulted nested block would be noise, so move the two
                // values up and drop it.
                if let Some(dynamics) = memory.dynamics.take() {
                    memory.pinned = Some(dynamics.pinned);
                    memory.relevance_weight = Some(dynamics.relevance_weight);
                }
            }
        }
        tracing::info!(
            "memory_list: done in {:?} entries={}",
            t0.elapsed(),
            memories.len()
        );
        Ok(memories)
    }

    /// Short semantic hits; call `expand_memory` for
    /// full content.
    /// WQ-9 T3.2: lexical (BM25) scores for the `memory_search` hybrid path.
    /// One query per FULLTEXT index; the calibrated max is kept per memory.
    async fn memory_lexical_scores(
        db: &Arc<dyn ibis_db::executor::Executor>,
        query: &str,
        where_sql: &str,
        bindings: &Bindings,
        limit: usize,
    ) -> crate::Result<std::collections::HashMap<String, f64>> {
        let sql = format!(
            "SELECT id, search::score(1) AS score FROM memory WHERE title @1@ $q AND {where_sql} \
             ORDER BY search::score(1) DESC LIMIT {limit};\n\
             SELECT id, search::score(1) AS score FROM memory WHERE content @1@ $q AND {where_sql} \
             ORDER BY search::score(1) DESC LIMIT {limit};"
        );
        let mut vars = bind(bindings.clone());
        vars.insert("q".into(), ibis_db::value::Value::from_t(query));
        let outcome = db
            .smart_query(&sql, vars)
            .await
            .map_err(|e| SearchError::other(format!("memory lexical search: {e}")))?;
        let mut scores = std::collections::HashMap::new();
        for statement in outcome.statements() {
            for row in rows::row_maps(statement) {
                let id = rows::record_id(rows::field(row, "id"));
                if id.is_empty() {
                    continue;
                }
                let score = crate::retrieval_boost::calibrate_lexical_score(rows::numeric_float(
                    rows::field(row, "score"),
                ));
                let entry = scores.entry(id).or_insert(0.0);
                if score > *entry {
                    *entry = score;
                }
            }
        }
        Ok(scores)
    }

    /// WQ-9 T4.2: applies the enforce-only search budget and the additive
    /// projection/strip rules to a ranked memory list. The budget cuts the
    /// ranked tail whole-item; `include_dynamics=false` strips the dynamics
    /// block and its top-level mirrors from the response.
    fn budget_search_payload(
        &self,
        mut memories: Vec<Memory>,
        include_dynamics: Option<bool>,
        skip_budget: bool,
    ) -> Vec<Memory> {
        if self.dynamics.is_enforce() && !skip_budget {
            let budgeted = crate::memory::payload::apply_memory_budget(
                memories,
                self.dynamics.payload_budget.memory_search_max_tokens,
            );
            memories = budgeted.memories;
            for memory in &mut memories {
                memory.truncated = budgeted.truncated;
                memory.omitted_count = budgeted.omitted_count;
            }
        }
        if self.dynamics.is_enforce() {
            for memory in &mut memories {
                if let Some(dynamics) = &memory.dynamics {
                    memory.pinned = Some(dynamics.pinned);
                    memory.relevance_weight = Some(dynamics.relevance_weight);
                }
            }
        }
        if !include_dynamics.unwrap_or(true) {
            for memory in &mut memories {
                memory.dynamics = None;
                memory.memory_tier.clear();
                memory.pinned = None;
                memory.relevance_weight = None;
                memory.synaptic_boost = None;
            }
        }
        memories
    }

    pub async fn search_memory(
        &self,
        actor_ctx: &crate::ActorContext,
        params: MemorySearchParams,
    ) -> crate::Result<Vec<Memory>> {
        let t0 = std::time::Instant::now();
        tracing::debug!(
            "memory_search: start (query_len={}, kinds={:?})",
            params.query.len(),
            params.kinds
        );
        let db = self.require_db()?;
        // WQ-12 T1.3: the default read path hides `details.review=pending`
        // rows; an explicit `details.review` filter wins over the knob.
        let review_filter = details::ReviewFilter::parse(&params.review)
            .map_err(|e| SearchError::other(format!("memory_search: {e}")))?;
        let review_explicit = params.details.contains_key("review");
        let ai = self
            .ai
            .as_ref()
            .ok_or_else(|| SearchError::Embedding("AI provider not configured".into()))?;
        let vector = ai.embed_text(&params.query).await.map_err(|e| {
            tracing::warn!(
                "memory_search: embed_text failed after {:?}: {e}",
                t0.elapsed()
            );
            SearchError::wrap("embedding failed", e)
        })?;
        tracing::debug!("memory_search: embedded in {:?}", t0.elapsed());

        // Status filter: empty defaults to currentness; the explicit `all`
        // marker (F4 §A.2) drops the status predicate entirely so archived /
        // superseded / stale rows surface too.
        let status_arg = params.status.trim().to_string();
        let status_all = temporal::memory_status_is_all(&status_arg);
        let mut status = status_arg;
        if status.is_empty() {
            status = "current".to_string();
        }
        let mut limit = params.limit;
        if limit == 0 {
            limit = 10;
        }
        let mut where_parts = vec!["embedding != NONE".to_string()];
        let mut bindings: Bindings = Vec::new();
        if !status_all {
            let (status_sql, status_bindings) = temporal::memory_status_filter_sql(&status);
            where_parts.push(status_sql);
            bindings.extend(status_bindings);
        }
        if let Some((filter, more)) = kinds_filter(&params.kinds) {
            where_parts.push(filter);
            bindings.extend(more);
        }
        // R7 gate (05/11): the graph scope predicate cannot ride the DiskANN
        // statement — `ORDER BY vector::distance::cosine` plus a graph
        // predicate makes the 4.0 engine fail IR verification ("a conversion
        // created an op outside the physical target"). The window runs without
        // the scope predicate; the scope resolves in its own statement and
        // filters the window in Rust.
        //
        // WQ-13 B4: the repo scope set is the `member_of` union (own memories
        // + shared memories into the repo's scopes); `scope=` narrows it to
        // one scope. Both resolve in the same indexed statement.
        let project = params.project_name.trim();
        // WQ-13 B6: a display name is not an identity; it selects no rows
        // (never an unfiltered search). With `scope=` the reachability cannot
        // be verified, so the call errors instead of hiding the mismatch.
        let project_repo_id = match repo_record_id(project) {
            Ok(id) => id,
            Err(_) if params.scope.trim().is_empty() => return Ok(Vec::new()),
            Err(err) => {
                return Err(SearchError::other(format!(
                    "cannot verify scope reachability: {err}"
                )))
            }
        };
        // WQ-13 D7 (B6.1): the queried repo's own lifecycle gates the whole
        // result. A tombstone is always empty; an archive only surfaces with
        // `include_archived=true`.
        if let Some(repo_id) = &project_repo_id {
            if !repo_query_visible(db.as_ref(), repo_id, params.include_archived).await? {
                return Ok(Vec::new());
            }
        }
        let scope_filter =
            resolve_scope_filter(db.as_ref(), &params.scope, params.include_archived).await?;
        if let (Some(repo_id), Some(scope)) = (&project_repo_id, &scope_filter) {
            ensure_scope_reachable(db.as_ref(), repo_id, scope, params.include_archived).await?;
        }
        let mut scope_predicates: Vec<String> = Vec::new();
        if let Some(repo_id) = &project_repo_id {
            scope_predicates.push(memory_scope_union_sql("", repo_id, params.include_archived));
        }
        if let Some(scope) = &scope_filter {
            scope_predicates.push(memory_scope_filter_sql(
                "",
                &scope.id,
                params.include_archived,
            ));
        }
        let scope_filter_active = !scope_predicates.is_empty();
        let actor = actor_ctx.resolve_trusted_actor(&params.actor);
        let (vis_filter, vis_bindings) = memory_visibility_filter(&params.visibility, &actor)?;
        where_parts.push(vis_filter);
        bindings.extend(vis_bindings);
        if !params.tags.is_empty() {
            if let Some((filter, more)) = tags_filter(&params.tags) {
                where_parts.push(filter);
                bindings.extend(more);
            }
        }
        // C7: scalar equality filters on structured details (`details.scope`
        // and friends). Keys are identifier-vetted before they enter the
        // field path; values bind (F-002).
        for (idx, (key, value)) in params.details.iter().enumerate() {
            if !details::key_is_safe(key) {
                return Err(SearchError::other(format!(
                    "details filter key {key:?} must match [A-Za-z0-9_]+"
                )));
            }
            let Some(bound) = details::details_filter_value(value) else {
                return Err(SearchError::other(format!(
                    "details filter {key:?} must be a string, number or boolean"
                )));
            };
            let var = format!("det_{idx}");
            bindings.push((var.clone(), bound));
            where_parts.push(format!("details.{key} = ${var}"));
        }
        // WQ-9 T4.2: optional tier / materialized-weight filters. Tier names
        // are a whitelist (never interpolated from user text); the weight
        // binds.
        if !params.tiers.is_empty() {
            let mut tiers: Vec<ibis_db::value::Value> = Vec::with_capacity(params.tiers.len());
            for tier in &params.tiers {
                let tier = tier.trim().to_lowercase();
                if !matches!(tier.as_str(), "fast" | "medium" | "slow") {
                    return Err(SearchError::other(format!(
                        "memory tier filter must be fast, medium or slow, got {tier:?}"
                    )));
                }
                tiers.push(ibis_db::value::Value::from_t(tier));
            }
            bindings.push(("tiers".into(), ibis_db::value::Value::from_t(tiers)));
            where_parts.push("memory_tier IN $tiers".to_string());
        }
        if let Some(min_weight) = params.min_weight {
            if !min_weight.is_finite() {
                return Err(SearchError::other(
                    "memory min_weight must be a finite number",
                ));
            }
            bindings.push((
                "min_weight".into(),
                ibis_db::value::Value::from_t(min_weight),
            ));
            where_parts.push("relevance_weight >= $min_weight".to_string());
        }
        if !review_explicit {
            if let Some(predicate) = review_filter.sql() {
                where_parts.push(predicate.to_string());
            }
        }

        // WQ-7: the fetch is a candidate window ranked by the DiskANN index; the
        // keyword/entity re-ranking rescores inside the window.
        let mut fetch_limit = limit.saturating_mul(3).min(45).max(limit);
        if scope_filter_active {
            // The scope filter runs after the window, so the window widens
            // once more to keep the in-scope pool comparable. This is the
            // existing pre-B4 2x rule, keyed on any scope-union filter (a
            // project-only search keeps its historical LIMIT).
            fetch_limit = fetch_limit.saturating_mul(2).min(90).max(limit);
        }
        let scope_ids: std::collections::HashSet<String> = if scope_filter_active {
            let scope_sql = format!(
                "SELECT VALUE id FROM {TABLE_MEMORY} WHERE {};",
                scope_predicates.join(" AND ")
            );
            let scope_outcome = db
                .execute(&scope_sql)
                .await
                .map_err(|e| SearchError::other(format!("search memory scope: {e}")))?;
            let scope_ids: std::collections::HashSet<String> = rows::normalize_rows(&scope_outcome)
                .unwrap_or_default()
                .iter()
                .map(rows::record_id)
                .filter(|id| !id.is_empty())
                .collect();
            scope_ids
        } else {
            std::collections::HashSet::new()
        };

        let where_sql = where_parts.join(" AND ");
        let sql = format!(
            "SELECT id, kind, title, string::slice(content, 0, {MEMORY_SEARCH_SUMMARY_RUNES}) AS content, status, confidence, visibility, owner, tags, branch, valid_from, valid_until, created_at, updated_at, store, details, memory_tier, surprise_score, residual_surprise, momentum_acc, relevance_weight, decay_rate, last_accessed_at, last_decay_at, access_count, pinned, structural_state, promotion_score, vector::similarity::cosine(embedding, $vec) AS score FROM memory WHERE {where_sql} ORDER BY vector::distance::cosine(embedding, $vec) LIMIT {fetch_limit};"
        );
        bindings.push(("vec".into(), crate::commit_meaning::vec_value_f32(&vector)));
        tracing::debug!(
            "memory_search: querying db (fetch_limit={fetch_limit}, vector_len={}, elapsed={:?})",
            vector.len(),
            t0.elapsed()
        );
        let outcome = db
            .smart_query(&sql, bind(bindings.clone()))
            .await
            .map_err(|e| SearchError::other(format!("search memory: {e}")))?;
        tracing::debug!("memory_search: db query returned in {:?}", t0.elapsed());
        let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
        let mut memories = memories_from_rows(&rows_values);
        if scope_filter_active {
            memories.retain(|mem| scope_ids.contains(&mem.id));
            tracing::debug!("memory_search: project scope kept={}", memories.len());
        }
        if !review_explicit {
            memories.retain(|mem| review_filter.keeps(&mem.details));
        }
        tracing::debug!(
            "memory_search: rows={} elapsed={:?}",
            memories.len(),
            t0.elapsed()
        );
        let (keywords, entities) = crate::retrieval_boost::tokenize_query(&params.query);
        tracing::debug!("memory_search: boosting (elapsed={:?})", t0.elapsed());
        let linked_symbols =
            crate::retrieval_boost::resolve_linked_symbols(self.db.as_ref(), &entities).await;
        tracing::debug!(
            "memory_search: linked_symbols={} elapsed={:?}",
            linked_symbols.len(),
            t0.elapsed()
        );
        // WQ-9 T3.2: hybrid retrieval (BM25 + vector), dynamics weight and
        // one-hop spreading. Only the enforce+retrieval gate changes the
        // ranking; shadow/off keep the historical path byte-for-byte.
        if self.dynamics.is_enforce() && self.dynamics.retrieval {
            let lex =
                Self::memory_lexical_scores(db, &params.query, &where_sql, &bindings, fetch_limit)
                    .await?;
            let now = chrono::Utc::now();
            let base_by_id: std::collections::HashMap<String, f64> = memories
                .iter()
                .map(|mem| {
                    let lexical = lex.get(&mem.id).copied().unwrap_or(0.0);
                    (mem.id.clone(), 0.70 * mem.score + 0.30 * lexical)
                })
                .collect();
            let mut top: Vec<(String, f64)> = base_by_id
                .iter()
                .map(|(id, score)| (id.clone(), *score))
                .collect();
            top.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            let active_ids: Vec<String> = top.iter().take(5).map(|(id, _)| id.clone()).collect();
            let active: std::collections::HashMap<String, f64> = active_ids
                .iter()
                .map(|id| (crate::memory::dynamics::repo::plain_record_id(id), 1.0))
                .collect();
            let candidates: Vec<String> = memories.iter().map(|mem| mem.id.clone()).collect();
            let edges = crate::memory::dynamics::repo::load_edges_for_spreading(
                db.as_ref(),
                &candidates,
                &active_ids,
            )
            .await
            .unwrap_or_else(|error| {
                tracing::warn!("memory_search: spreading prefetch failed: {error}");
                Vec::new()
            });

            let mut hits: Vec<crate::retrieval_boost::ScoredHit> = memories
                .iter()
                .enumerate()
                .map(|(i, mem)| crate::retrieval_boost::ScoredHit {
                    text: format!("{} {} {}", mem.title, mem.content, mem.kind),
                    path: String::new(),
                    tags: mem.tags.clone(),
                    score: base_by_id.get(&mem.id).copied().unwrap_or(mem.score),
                    id: mem.id.clone(),
                    payload: i,
                    channel: String::new(),
                })
                .collect();
            crate::retrieval_boost::apply_multi_signal_boost(
                &mut hits,
                &keywords,
                &entities,
                &linked_symbols,
            );
            let by_id: std::collections::HashMap<&str, &Memory> =
                memories.iter().map(|mem| (mem.id.as_str(), mem)).collect();
            let mut syn_by_id: std::collections::HashMap<String, f64> =
                std::collections::HashMap::new();
            for hit in &mut hits {
                let Some(mem) = by_id.get(hit.id.as_str()) else {
                    continue;
                };
                if let Some(dynamics) = crate::memory::dynamics::retrieval::for_memory(mem, now) {
                    let synaptic = crate::memory::dynamics::retrieval::synaptic_boost(
                        &hit.id, &active, &edges,
                    );
                    syn_by_id.insert(hit.id.clone(), synaptic);
                    hit.score =
                        crate::memory::dynamics::retrieval::rank(hit.score, &dynamics, synaptic);
                }
            }
            hits.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.id.cmp(&b.id))
            });
            let mut boosted = Vec::with_capacity(limit.min(hits.len()));
            for hit in hits.into_iter().take(limit) {
                let Some(mem) = by_id.get(hit.id.as_str()) else {
                    continue;
                };
                let mut mem = (*mem).clone();
                mem.score = hit.score;
                mem.decay_applied = true;
                mem.synaptic_boost = syn_by_id.get(&hit.id).copied();
                mem.content = shorten_memory_content(&mem.content);
                boosted.push(mem);
            }
            let boosted =
                self.budget_search_payload(boosted, params.include_dynamics, params.skip_budget);
            self.record_memory_activity(
                actor_ctx,
                &params.query,
                &params.actor,
                &params.session_key,
                &boosted,
                "vector",
            )
            .await;
            tracing::debug!(
                "memory_search: dynamics hybrid done in {:?} hits={}",
                t0.elapsed(),
                boosted.len()
            );
            return Ok(boosted);
        }

        let mut hits: Vec<crate::retrieval_boost::ScoredHit> = memories
            .iter()
            .enumerate()
            .map(|(i, mem)| crate::retrieval_boost::ScoredHit {
                text: format!("{} {} {}", mem.title, mem.content, mem.kind),
                path: String::new(),
                tags: mem.tags.clone(),
                score: mem.score,
                id: mem.id.clone(),
                payload: i,
                channel: String::new(),
            })
            .collect();
        crate::retrieval_boost::apply_multi_signal_boost(
            &mut hits,
            &keywords,
            &entities,
            &linked_symbols,
        );
        let mut boosted: Vec<Memory> = Vec::with_capacity(hits.len());
        for hit in hits {
            let Some(mem) = memories.get_mut(hit.payload) else {
                continue;
            };
            let mut mem = mem.clone();
            mem.score = hit.score;
            mem.content = shorten_memory_content(&mem.content);
            boosted.push(mem);
            if boosted.len() >= limit {
                break;
            }
        }
        let boosted =
            self.budget_search_payload(boosted, params.include_dynamics, params.skip_budget);
        self.record_memory_activity(
            actor_ctx,
            &params.query,
            &params.actor,
            &params.session_key,
            &boosted,
            "vector",
        )
        .await;
        tracing::debug!(
            "memory_search: done in {:?} hits={}",
            t0.elapsed(),
            boosted.len()
        );
        Ok(boosted)
    }

    /// Complete memory rows for the requested IDs.
    pub async fn expand_memory(
        &self,
        actor_ctx: &crate::ActorContext,
        ids: &[String],
        explicit_actor: &str,
    ) -> crate::Result<Vec<Memory>> {
        let db = self.require_db()?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut safe_ids: Vec<String> = Vec::with_capacity(ids.len());
        for id in ids {
            let id = id.trim();
            require_memory_record_id(id)?;
            safe_ids.push(id.to_string());
        }
        let actor = actor_ctx.resolve_trusted_actor(explicit_actor);
        let (vis_filter, bindings) = memory_visibility_filter("", &actor)?;
        let sql = format!(
            "SELECT * FROM [{}] WHERE {vis_filter};",
            safe_ids.join(", ")
        );
        let outcome = db
            .smart_query(&sql, bind(bindings))
            .await
            .map_err(|e| SearchError::other(format!("expand memory: {e}")))?;
        let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
        Ok(memories_from_rows(&rows_values))
    }

    /// One full memory with provenance and history.
    pub async fn memory_expand(
        &self,
        actor_ctx: &crate::ActorContext,
        id: &str,
        depth: usize,
        explicit_actor: &str,
    ) -> crate::Result<MemoryExpansion> {
        let t0 = std::time::Instant::now();
        let memories = self
            .expand_memory(actor_ctx, &[id.to_string()], explicit_actor)
            .await?;
        let memory = memories
            .into_iter()
            .next()
            .ok_or_else(|| SearchError::other(format!("memory {id} not found")))?;
        let history = self
            .memory_history(actor_ctx, id, depth, explicit_actor)
            .await?;

        let db = self.require_db()?;
        let sql = format!("SELECT out FROM {ES_DERIVED_FROM} WHERE in = {id};");
        let outcome = db
            .execute(&sql)
            .await
            .map_err(|e| SearchError::other(format!("expand memory provenance: {e}")))?;
        let mut derived: Vec<String> = Vec::new();
        if let Some(rows_values) = rows::normalize_rows(&outcome) {
            for row in rows::object_rows(&rows_values) {
                let record_id = rows::record_id(rows::field(row, "out"));
                if !record_id.is_empty() {
                    derived.push(record_id);
                }
            }
        }

        let workstream = self.memory_workstream(id).await?;
        // WQ-9 T4.2 residual 2: the main body is capped at
        // `memory_expand_max_tokens` (title + content + envelope) with a
        // head/tail cut; the lineage keeps its own independent budget (the
        // full configured value, never reduced by the main body). Off/shadow
        // keep the pre-T4.2 payload: no cut, no additive fields.
        let cap = self.dynamics.payload_budget.memory_expand_max_tokens;
        let mut main_truncated = false;
        let mut main_original_tokens = 0usize;
        let mut memory = memory;
        if self.dynamics.is_enforce() {
            let budgeted = crate::memory::payload::apply_memory_body_budget(memory, cap);
            main_truncated = budgeted.truncated;
            if budgeted.truncated {
                main_original_tokens = budgeted.original_tokens;
            }
            memory = budgeted.memory;
        }
        let chain = if self.dynamics.is_enforce() {
            // The history includes the expanded memory itself; mirror the
            // capped body there so the same memory is not serialized twice
            // uncut. This is not a lineage cut: the entry, order and every
            // graph field stay, only the duplicate body matches the main one.
            let mut history = history;
            for entry in &mut history {
                if entry.id == memory.id {
                    *entry = memory.clone();
                }
            }
            crate::memory::payload::apply_memory_budget(history, cap)
        } else {
            crate::memory::payload::BudgetedMemories {
                memories: history,
                tokens: 0,
                truncated: false,
                omitted_count: 0,
            }
        };
        tracing::info!(
            "memory_expand: done in {:?} id={} chain={} truncated={} main_truncated={}",
            t0.elapsed(),
            id,
            chain.memories.len(),
            chain.truncated,
            main_truncated
        );
        Ok(MemoryExpansion {
            memory,
            supersedes_chain: chain.memories,
            derived_from: derived,
            workstream,
            truncated: chain.truncated,
            omitted_count: chain.omitted_count,
            main_truncated,
            main_original_tokens,
        })
    }

    /// `memoryWorkstream.
    async fn memory_workstream(&self, id: &str) -> crate::Result<Option<Workstream>> {
        let db = self.require_db()?;
        let sql = format!("SELECT out.* FROM {ES_PART_OF_WORKSTREAM} WHERE in = {id};");
        let outcome = db
            .execute(&sql)
            .await
            .map_err(|e| SearchError::other(format!("expand memory workstream: {e}")))?;
        let Some(rows_values) = rows::normalize_rows(&outcome) else {
            return Ok(None);
        };
        let objects = rows::object_rows(&rows_values);
        let Some(row) = objects.first() else {
            return Ok(None);
        };
        Ok(Some(Workstream {
            id: rows::record_id(rows::field(row, "id")),
            name: rows::scalar_string(rows::field(row, "name")),
            status: rows::scalar_string(rows::field(row, "status")),
        }))
    }

    /// Supersession lineage ordered oldest → newest, by id or subject phrase
    ///
    pub async fn memory_history(
        &self,
        actor_ctx: &crate::ActorContext,
        id_or_subject: &str,
        depth: usize,
        explicit_actor: &str,
    ) -> crate::Result<Vec<Memory>> {
        let db = self.require_db()?;
        let depth = depth.clamp(1, 5);
        let actor = actor_ctx.resolve_trusted_actor(explicit_actor);
        let (vis_filter, vis_bindings) = memory_visibility_filter("", &actor)?;
        let id = id_or_subject.trim();
        let id = if !ibis_db::ids::is_safe_record_id(id) {
            self.memory_id_for_subject(id, &vis_filter, bind(vis_bindings.clone()))
                .await?
        } else {
            id.to_string()
        };
        require_memory_record_id(&id)?;

        let sql = format!("SELECT * FROM {id} WHERE {vis_filter};");
        let outcome = db
            .smart_query(&sql, bind(vis_bindings.clone()))
            .await
            .map_err(|e| SearchError::other(format!("query memory history: {e}")))?;
        let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
        let self_memories = memories_from_rows(&rows_values);
        if self_memories.is_empty() {
            return Ok(Vec::new());
        }
        let mut visited = std::collections::HashSet::new();
        visited.insert(id.clone());
        let mut older = self
            .walk_memory_supersession(
                &id,
                depth,
                true,
                &mut visited,
                &vis_filter,
                bind(vis_bindings.clone()),
            )
            .await?;
        let newer = self
            .walk_memory_supersession(
                &id,
                depth,
                false,
                &mut visited,
                &vis_filter,
                bind(vis_bindings),
            )
            .await?;
        older.reverse();
        let mut history = Vec::with_capacity(older.len() + self_memories.len() + newer.len());
        history.extend(older);
        history.extend(self_memories);
        history.extend(newer);
        Ok(history)
    }

    /// `walkMemorySupersession.
    async fn walk_memory_supersession(
        &self,
        start_id: &str,
        depth: usize,
        older: bool,
        visited: &mut std::collections::HashSet<String>,
        vis_filter: &str,
        vis_bindings: ibis_db::executor::Vars,
    ) -> crate::Result<Vec<Memory>> {
        let db = self.require_db()?;
        let mut lineage = Vec::with_capacity(depth);
        let mut current_id = start_id.to_string();
        for _hop in 0..depth {
            let sql = if older {
                format!("SELECT * FROM {current_id}->{ES_SUPERSEDES}->{TABLE_MEMORY} WHERE {vis_filter};")
            } else {
                format!("SELECT * FROM {current_id}<-{ES_SUPERSEDES}<-{TABLE_MEMORY} WHERE {vis_filter};")
            };
            let outcome = db
                .smart_query(&sql, vis_bindings.clone())
                .await
                .map_err(|e| SearchError::other(format!("query memory history: {e}")))?;
            let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
            let memories = memories_from_rows(&rows_values);
            let Some(next) = memories.first() else {
                break;
            };
            if next.id.is_empty() || visited.contains(&next.id) {
                break;
            }
            visited.insert(next.id.clone());
            lineage.push(next.clone());
            current_id = next.id.clone();
        }
        Ok(lineage)
    }

    /// `memoryIDForSubject.
    async fn memory_id_for_subject(
        &self,
        subject: &str,
        vis_filter: &str,
        vis_bindings: ibis_db::executor::Vars,
    ) -> crate::Result<String> {
        if subject.is_empty() {
            return Err(SearchError::other("memory id or subject is required"));
        }
        let db = self.require_db()?;
        let lowered = subject.to_lowercase();
        let mut bindings = vis_bindings;
        bindings.insert(
            "subject".into(),
            ibis_db::value::Value::from_t(lowered.as_str()),
        );
        // F05/D4: the subject is searched on the TITLE index too (the WQ-7
        // lexical rewrite dropped it) — one FULLTEXT index per field, so the
        // two rank lists are fused client-side: best BM25 wins, ties break
        // deterministically on the content match first, then by id.
        let title_sql = format!(
            "SELECT id, search::score(1) as score FROM memory WHERE ({vis_filter}) AND title @1@ $subject ORDER BY search::score(1) DESC LIMIT 1;"
        );
        let content_sql = format!(
            "SELECT id, search::score(1) as score FROM memory WHERE ({vis_filter}) AND content @1@ $subject ORDER BY search::score(1) DESC LIMIT 1;"
        );
        let mut candidates: Vec<(String, f64, &str)> = Vec::with_capacity(2);
        for (sql, source) in [(content_sql, "content"), (title_sql, "title")] {
            let outcome = db
                .smart_query(&sql, bindings.clone())
                .await
                .map_err(|e| SearchError::other(format!("find memory history subject: {e}")))?;
            let Some(rows_values) = rows::normalize_rows(&outcome) else {
                continue;
            };
            if let Some(row) = rows::object_rows(&rows_values).first() {
                let id = rows::record_id(rows::field(row, "id"));
                if id.is_empty() {
                    continue;
                }
                candidates.push((id, rows::numeric_float(rows::field(row, "score")), source));
            }
        }
        candidates.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                // Deterministic tie-break: content match first, then id.
                .then_with(|| source_rank(a.2).cmp(&source_rank(b.2)))
                .then_with(|| a.0.cmp(&b.0))
        });
        let Some((id, _, _)) = candidates.first() else {
            return Err(SearchError::other(format!(
                "memory subject {subject:?} not found"
            )));
        };
        let id = id.clone();
        require_memory_record_id(&id)
            .map_err(|_| SearchError::other("memory subject query returned invalid id"))?;
        Ok(id)
    }
}

/// Deterministic tie-break order for the subject-search sources: a content
/// match outranks an equal-scored title match.
fn source_rank(source: &str) -> u8 {
    if source == "content" {
        0
    } else {
        1
    }
}

/// `authorizeMemoryMutation.
pub(crate) fn authorize_memory_mutation(memory: &Memory, actor: &str) -> crate::Result<()> {
    if memory.owner.trim() == actor {
        return Ok(());
    }
    if memory.visibility == "personal" {
        return Err(SearchError::other(format!(
            "personal memory {} is writable only by owner {:?}; share it before team changes",
            memory.id, memory.owner
        )));
    }
    Err(SearchError::other(format!(
        "team memory {} is writable only by owner {:?}; create a new memory that supersedes it",
        memory.id, memory.owner
    )))
}

/// `mutationActor: personal rows require a trusted non-anonymous actor;
/// team rows keep the anonymous-local "unknown" owner path.
pub(crate) fn mutation_actor(
    actor_ctx: &crate::ActorContext,
    memory: &Memory,
    explicit: &str,
) -> String {
    if memory.visibility == "personal" {
        return actor_ctx.resolve_trusted_actor(explicit);
    }
    if actor_ctx.actor_is_remote_untrusted() {
        return String::new();
    }
    actor_ctx.resolve_actor(explicit)
}

/// Edge table names used by the memory flows.
///
/// WQ-13 B6.1: `has_memory` is gone. Ownership is `memory.project`; the
/// scope union reads `member_of`.
pub(crate) const ES_SUPERSEDES: &str = "supersedes";
pub(crate) const ES_DERIVED_FROM: &str = "derived_from";
pub(crate) const ES_PART_OF_WORKSTREAM: &str = "part_of_workstream";
pub(crate) const ES_HAS_REASONING: &str = "has_reasoning";
pub(crate) const ES_CHANGED: &str = "changed";
pub(crate) const ES_IMPLEMENTS: &str = "implements";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_record_key_strips_wrapping() {
        assert_eq!(memory_record_key("memory:⟨mem_x⟩").unwrap(), "mem_x");
        assert_eq!(memory_record_key("memory:mem_x").unwrap(), "mem_x");
        assert!(memory_record_key("commit:abc").is_err());
    }

    #[test]
    fn first_line_caps_runes() {
        assert_eq!(first_line("alpha\nbeta", 80), "alpha");
        assert_eq!(first_line(&"x".repeat(100), 80), "x".repeat(80));
    }

    #[test]
    fn repo_record_id_requires_an_assigned_or_legacy_record_id() {
        // WQ-13 B6: identity is assigned. A display name is not derived.
        assert!(repo_record_id("Ibis Assistant").is_err());
        assert_eq!(repo_record_id("  ").expect("empty"), None);
        let assigned = ibis_db::ids::new_repo_id();
        assert_eq!(
            repo_record_id(&assigned).expect("assigned"),
            Some(assigned.clone())
        );
        assert_eq!(
            repo_record_id("repo:⟨legacy_slug⟩").expect("legacy row id"),
            Some("repo:⟨legacy_slug⟩".to_string()),
            "an existing legacy record id passes through, never re-derived"
        );
    }

    #[test]
    fn id_validation_rejects_other_tables() {
        assert!(require_memory_record_id("memory:⟨a⟩").is_ok());
        assert!(require_memory_record_id("key_usage:one").is_err());
        assert!(require_memory_record_id("not an id").is_err());
        assert!(validate_memory_confidence(2.0).is_err());
        assert!(validate_memory_confidence(0.7).is_ok());
    }

    #[test]
    fn shorten_memory_content_is_rune_bounded() {
        assert_eq!(
            shorten_memory_content(&"x".repeat(300)).chars().count(),
            240
        );
        assert_eq!(shorten_memory_content("short"), "short");
    }

    fn expansion_memory(id: &str, content: String, tier: &str) -> Memory {
        Memory {
            id: id.to_string(),
            kind: "decision".to_string(),
            title: format!("title {id}"),
            content,
            status: "current".to_string(),
            confidence: 0.9,
            visibility: "team".to_string(),
            memory_tier: tier.to_string(),
            ..Default::default()
        }
    }

    fn expansion_row(memory: &Memory) -> ibis_db::value::Value {
        use crate::test_support::obj;
        use ibis_db::value::Value;

        obj(vec![
            ("id", Value::from_t(memory.id.as_str())),
            ("kind", Value::from_t(memory.kind.as_str())),
            ("title", Value::from_t(memory.title.as_str())),
            ("content", Value::from_t(memory.content.as_str())),
            ("status", Value::from_t(memory.status.as_str())),
            ("confidence", Value::from_t(memory.confidence)),
            ("visibility", Value::from_t(memory.visibility.as_str())),
            ("memory_tier", Value::from_t(memory.memory_tier.as_str())),
        ])
    }

    /// Fake store for `memory_expand`: the expand query, the history self row,
    /// and the older-supersession walk (nearest first) are routed by id.
    fn expansion_service(
        main: &Memory,
        older: &[Memory],
        mode: &str,
        max_tokens: u32,
    ) -> (
        std::sync::Arc<crate::test_support::FakeDb>,
        crate::search::SearchService,
    ) {
        use crate::test_support::{fake_ai, rows_of, FakeDb};

        let mut return_data: Vec<(String, ibis_db::value::Value)> = vec![
            (
                format!("FROM [{}]", main.id),
                rows_of(vec![expansion_row(main)]),
            ),
            (
                format!("FROM {} WHERE", main.id),
                rows_of(vec![expansion_row(main)]),
            ),
        ];
        let mut from = main.id.clone();
        for memory in older {
            return_data.push((format!("{from}->"), expansion_row(memory)));
            from = memory.id.clone();
        }
        let fake = std::sync::Arc::new(FakeDb {
            return_data,
            ..Default::default()
        });
        let mut service = crate::search::SearchService::new(Some(fake.clone()), Some(fake_ai()));
        service.dynamics = crate::memory::dynamics::DynamicsSettings::from_config(
            &ibis_core::config::MemoryDynamicsConfig {
                enabled: true,
                mode: mode.to_string(),
                payload_budget: ibis_core::config::MemoryDynamicsPayloadBudgetConfig {
                    memory_expand_max_tokens: max_tokens,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        (fake, service)
    }

    #[tokio::test]
    async fn memory_expand_caps_a_hundred_kb_main_body() {
        let marker = crate::memory::payload::MEMORY_TRUNCATION_MARKER;
        let main = expansion_memory(
            "memory:big",
            format!("HEAD{}TAIL", "x".repeat(100_000 - 8)),
            "slow",
        );
        let original_tokens = crate::memory::payload::estimate_memory_tokens(&main);
        let (_fake, service) = expansion_service(&main, &[], "enforce", 4_000);

        let expansion = service
            .memory_expand(&crate::ActorContext::LOCAL, &main.id, 1, "")
            .await
            .expect("expand");

        assert!(expansion.main_truncated);
        assert_eq!(expansion.main_original_tokens, original_tokens);
        assert!(
            crate::memory::payload::estimate_memory_tokens(&expansion.memory) <= 4_000,
            "main body is {} tokens",
            crate::memory::payload::estimate_memory_tokens(&expansion.memory)
        );
        assert_eq!(expansion.memory.id, main.id);
        assert_eq!(expansion.memory.title, main.title);
        assert_eq!(expansion.memory.memory_tier, "slow");
        assert!(expansion.memory.content.starts_with("HEAD"));
        assert!(expansion.memory.content.ends_with("TAIL"));
        assert!(expansion.memory.content.contains(marker));
        assert!(!expansion.truncated, "the lineage fits its own budget");
        assert_eq!(expansion.supersedes_chain.len(), 1);
        assert!(
            expansion.supersedes_chain[0].content.contains(marker),
            "the self row mirrors the capped body"
        );

        let json = serde_json::to_value(&expansion).expect("serialize");
        assert_eq!(json["main_truncated"], true);
        assert_eq!(json["main_original_tokens"], original_tokens);
    }

    #[tokio::test]
    async fn memory_expand_leaves_a_small_memory_unchanged() {
        let main = expansion_memory("memory:small", "short body".to_string(), "fast");
        let (_fake, service) = expansion_service(&main, &[], "enforce", 4_000);

        let expansion = service
            .memory_expand(&crate::ActorContext::LOCAL, &main.id, 1, "")
            .await
            .expect("expand");

        assert!(!expansion.main_truncated);
        assert_eq!(expansion.main_original_tokens, 0);
        assert_eq!(expansion.memory, main);
        assert!(!expansion.truncated);
        let json = serde_json::to_value(&expansion).expect("serialize");
        assert!(json.get("main_truncated").is_none());
        assert!(json.get("main_original_tokens").is_none());
    }

    #[tokio::test]
    async fn memory_expand_cuts_a_huge_lineage_tail_and_reports_it() {
        let main = expansion_memory("memory:main", "small main".to_string(), "fast");
        let huge = expansion_memory("memory:older-huge", "y".repeat(100_000), "slow");
        let (_fake, service) =
            expansion_service(&main, std::slice::from_ref(&huge), "enforce", 4_000);

        let expansion = service
            .memory_expand(&crate::ActorContext::LOCAL, &main.id, 1, "")
            .await
            .expect("expand");

        assert!(!expansion.main_truncated);
        assert!(expansion.truncated, "the lineage tail was cut");
        assert_eq!(expansion.omitted_count, 1);
        assert_eq!(expansion.supersedes_chain.len(), 1);
        assert_eq!(expansion.supersedes_chain[0].id, huge.id);
    }

    #[tokio::test]
    async fn memory_expand_lineage_budget_is_independent_from_the_main_cap() {
        let main = expansion_memory(
            "memory:big",
            format!("HEAD{}TAIL", "x".repeat(100_000 - 8)),
            "slow",
        );
        let nearest = expansion_memory("memory:older-near", "n".repeat(900), "medium");
        let oldest = expansion_memory("memory:older-far", "f".repeat(900), "medium");
        let (_fake, service) =
            expansion_service(&main, &[nearest.clone(), oldest.clone()], "enforce", 4_000);

        let expansion = service
            .memory_expand(&crate::ActorContext::LOCAL, &main.id, 2, "")
            .await
            .expect("expand");

        assert!(expansion.main_truncated);
        // The pre-cap code subtracted the (huge) main body from the lineage
        // budget, which left zero and kept only the first lineage row. Both
        // older rows must survive: the budgets are independent.
        assert_eq!(expansion.supersedes_chain.len(), 2);
        assert_eq!(expansion.supersedes_chain[0].id, oldest.id);
        assert_eq!(expansion.supersedes_chain[1].id, nearest.id);
        assert!(expansion.truncated, "the capped self row no longer fits");
    }

    #[tokio::test]
    async fn memory_expand_off_and_shadow_keep_the_pre_t42_shape() {
        for mode in ["off", "shadow"] {
            let main = expansion_memory(
                "memory:big",
                format!("HEAD{}TAIL", "x".repeat(100_000 - 8)),
                "slow",
            );
            let (_fake, service) = expansion_service(&main, &[], mode, 4_000);

            let expansion = service
                .memory_expand(&crate::ActorContext::LOCAL, &main.id, 1, "")
                .await
                .expect("expand");

            assert!(!expansion.main_truncated, "{mode}");
            assert_eq!(expansion.main_original_tokens, 0, "{mode}");
            assert_eq!(expansion.memory, main, "{mode}");
            assert!(!expansion.truncated, "{mode}");
            assert_eq!(expansion.supersedes_chain.len(), 1, "{mode}");
            assert_eq!(
                expansion.supersedes_chain[0].content, main.content,
                "{mode}"
            );
            let json = serde_json::to_value(&expansion).expect("serialize");
            assert!(json.get("main_truncated").is_none(), "{mode}");
            assert!(json.get("main_original_tokens").is_none(), "{mode}");
        }
    }

    #[test]
    fn memory_expansion_old_json_decodes() {
        let legacy = r#"{"memory":{"id":"memory:m1","kind":"decision","content":"x","status":"current","confidence":0.9,"visibility":"team"},"supersedes_chain":[],"derived_from":[]}"#;
        let expansion: MemoryExpansion =
            serde_json::from_str(legacy).expect("legacy expansion decode");
        assert!(!expansion.main_truncated);
        assert_eq!(expansion.main_original_tokens, 0);
    }

    fn search_service_with_one_memory() -> (
        std::sync::Arc<crate::test_support::FakeDb>,
        crate::search::SearchService,
    ) {
        use crate::test_support::{fake_ai, obj, rows_of, FakeDb};
        use ibis_db::value::Value;

        let fake = std::sync::Arc::new(FakeDb::new(vec![(
            "FROM memory",
            rows_of(vec![obj(vec![
                ("id", Value::from_t("memory:1")),
                ("kind", Value::from_t("fact")),
                ("title", Value::from_t("clamp cap")),
                ("content", Value::from_t("regression row")),
                ("status", Value::from_t("current")),
                ("visibility", Value::from_t("team")),
                ("score", Value::from_t(0.9f64)),
            ])]),
        )]));
        let svc = crate::search::SearchService::new(Some(fake.clone()), Some(fake_ai()));
        (fake, svc)
    }

    /// Regression: `(limit * 3).clamp(limit, 45)` panicked with `min > max`
    /// when the IDE memory tree asked for `limit=50`; the panic killed the
    /// handler task and the MCP call hung until timeout.
    #[tokio::test]
    async fn search_memory_limit_above_fetch_cap_does_not_panic() {
        let (fake, svc) = search_service_with_one_memory();
        let hits = svc
            .search_memory(
                &crate::ActorContext::LOCAL,
                MemorySearchParams {
                    query: "regression".into(),
                    limit: 50,
                    ..Default::default()
                },
            )
            .await
            .expect("limit=50 must not panic the fetch-limit clamp");
        assert_eq!(hits.len(), 1);

        let smart = fake.smart_calls.lock().unwrap().clone();
        let sql = smart
            .iter()
            .find(|q| q.contains("FROM memory"))
            .expect("memory query");
        assert!(
            sql.contains("LIMIT 50"),
            "fetch pool must never drop below the requested limit: {sql}"
        );
    }

    /// The wider candidate pool still applies for limits below the cap.
    #[tokio::test]
    async fn search_memory_widens_fetch_pool_below_cap() {
        let (fake, svc) = search_service_with_one_memory();
        svc.search_memory(
            &crate::ActorContext::LOCAL,
            MemorySearchParams {
                query: "regression".into(),
                limit: 5,
                ..Default::default()
            },
        )
        .await
        .expect("limit=5");

        let smart = fake.smart_calls.lock().unwrap().clone();
        let sql = smart
            .iter()
            .find(|q| q.contains("FROM memory"))
            .expect("memory query");
        assert!(
            sql.contains("LIMIT 15"),
            "expected 3x widening below the cap: {sql}"
        );
    }

    /// R7 gate regression (WQ-7 "da correggere" #9): the project scope
    /// predicate must not ride the DiskANN statement — on 4.0 the mix fails
    /// IR verification ("a conversion created an op outside the physical
    /// target"). The window stays scope-free and the union resolves in its
    /// own indexed statement, filtering the window in Rust.
    ///
    /// WQ-13 B4/B6.1: the scope statement is the `member_of` union gated by
    /// the owner-repo lifecycle; the DiskANN window stays predicate-free.
    #[tokio::test]
    async fn search_memory_project_scope_keeps_the_knn_statement_graph_free() {
        use crate::test_support::{fake_ai, obj, rows_of, FakeDb};
        use ibis_db::value::Value;

        let fake = std::sync::Arc::new(FakeDb::new(vec![
            (
                "SELECT VALUE id FROM memory",
                rows_of(vec![Value::from_t("memory:1")]),
            ),
            (
                "FROM memory",
                rows_of(vec![obj(vec![
                    ("id", Value::from_t("memory:1")),
                    ("kind", Value::from_t("fact")),
                    ("title", Value::from_t("clamp cap")),
                    ("content", Value::from_t("regression row")),
                    ("status", Value::from_t("current")),
                    ("visibility", Value::from_t("team")),
                    ("score", Value::from_t(0.9f64)),
                ])]),
            ),
        ]));
        let svc = crate::search::SearchService::new(Some(fake.clone()), Some(fake_ai()));
        let hits = svc
            .search_memory(
                &crate::ActorContext::LOCAL,
                MemorySearchParams {
                    project_name: "repo:⟨ibis_assistant⟩".into(),
                    query: "regression".into(),
                    limit: 5,
                    ..Default::default()
                },
            )
            .await
            .expect("project-scoped search must not fail IR verification");
        assert_eq!(hits.len(), 1, "the in-scope window row must survive");

        let scope_sql = fake
            .execute_calls
            .lock()
            .unwrap()
            .iter()
            .find(|q| q.contains("SELECT VALUE id FROM memory"))
            .cloned()
            .expect("scope statement");
        assert!(
            scope_sql.contains("project = repo:⟨ibis_assistant⟩")
                && scope_sql.contains("FROM member_of")
                && scope_sql.contains("FROM scope")
                && scope_sql.contains("FROM repo WHERE status = 'active'"),
            "the scope statement keeps the member_of union and the D7 owner gate: {scope_sql}"
        );

        let window_sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .clone()
            .iter()
            .find(|q| q.contains("ORDER BY vector::distance::cosine"))
            .cloned()
            .expect("DiskANN window statement");
        assert!(
            !window_sql.contains("member_of") && !window_sql.contains("project ="),
            "the DiskANN window must not carry the scope predicate: {window_sql}"
        );
        assert!(
            window_sql.contains("LIMIT 30"),
            "the window widens once more to absorb the post-filter: {window_sql}"
        );
    }

    /// WQ-13 B4: `status=all` stays the memory-status marker; the scope
    /// lifecycle predicate is independent of it.
    #[tokio::test]
    async fn list_memories_status_all_keeps_the_scope_lifecycle_filter() {
        let (fake, svc) = search_service_with_one_memory();
        svc.list_memories(
            &crate::ActorContext::LOCAL,
            MemoryListParams {
                project_name: "repo:⟨ibis_assistant⟩".into(),
                status: "all".into(),
                include_archived: true,
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .expect("all marker with a project scope");
        let sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .clone()
            .iter()
            .find(|q| q.contains("FROM memory"))
            .cloned()
            .expect("memory query");
        assert!(
            !sql.contains("$status_filter") && !sql.contains("status = 'current'"),
            "status=all drops the memory status predicate: {sql}"
        );
        assert!(
            sql.contains("status != 'deleted'") && sql.contains("FROM member_of"),
            "include_archived widens the scope lifecycle only: {sql}"
        );
    }

    /// WQ-13 B4/B6.1 regression: the hot list WHERE is the member_of union
    /// gated by the owner-repo lifecycle, with scalar ownership.
    #[tokio::test]
    async fn list_memories_project_scope_uses_the_union_and_repo_lifecycle() {
        let (fake, svc) = search_service_with_one_memory();
        svc.list_memories(
            &crate::ActorContext::LOCAL,
            MemoryListParams {
                project_name: "repo:⟨ibis_assistant⟩".into(),
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .expect("scoped browse");
        let sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .clone()
            .iter()
            .find(|q| q.contains("FROM memory"))
            .cloned()
            .expect("memory query");
        assert!(
            sql.contains("project = repo:⟨ibis_assistant⟩") && sql.contains("FROM member_of"),
            "the list filter is the scope union: {sql}"
        );
        assert!(
            sql.contains("project IN (SELECT VALUE id FROM repo WHERE status = 'active')"),
            "the list filter carries the D7 owner-repo gate: {sql}"
        );
    }

    /// WQ-13 B4/B6.1: the SQL builders carry the scope and owner-repo
    /// lifecycle predicates; ownership is the scalar `project`, never a graph
    /// edge.
    #[test]
    fn wq13_b4_scope_union_sql_carries_the_lifecycle_predicates() {
        let repo = "repo:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩";
        let active = memory_scope_union_sql("", repo, false);
        assert!(active.contains(&format!("project = {repo}")));
        assert!(active.contains("FROM member_of"));
        assert!(active.contains("FROM scope"));
        assert!(active.contains("status = 'active'"));
        assert!(active.contains("project IN (SELECT VALUE id FROM repo WHERE status = 'active')"));
        assert!(active.contains("project NOT IN (SELECT VALUE id FROM repo)"));

        let widened = memory_scope_union_sql("in.", repo, true);
        assert!(widened.contains("in.project ="));
        assert!(widened.contains("status != 'deleted'"));
        assert!(!widened.contains("status = 'active'"));
        assert!(
            widened.contains("in.project IN (SELECT VALUE id FROM repo WHERE status != 'deleted')")
        );
        assert!(widened.contains("in.project NOT IN (SELECT VALUE id FROM repo)"));

        let scope = "scope:⟨01ARZ3NDEKTSV4RRFFQ69G5FAW⟩";
        let one = memory_scope_filter_sql("", scope, false);
        assert!(one.contains(&format!("out = {scope}")));
        assert!(one.contains("project IN"));
        assert!(one.contains("status = 'active'"));
        assert!(one.contains("project IN (SELECT VALUE id FROM repo WHERE status = 'active')"));

        let one_widened = memory_scope_filter_sql("", scope, true);
        assert!(one_widened.contains("status != 'deleted'"));
        assert!(!one_widened.contains("status = 'active'"));
    }

    /// WQ-13 D7 (B6.1): the queried repo's own status gates the result.
    #[tokio::test]
    async fn list_memories_hides_archived_and_deleted_repo_owners() {
        use crate::test_support::{obj, rows_of, FakeDb};
        use ibis_db::value::Value;

        for (status, include_archived, expected) in [
            ("active", false, 1),
            ("archived", false, 0),
            ("archived", true, 1),
            ("deleted", false, 0),
            ("deleted", true, 0),
        ] {
            let fake = std::sync::Arc::new(FakeDb::new(vec![
                (
                    "SELECT status FROM repo",
                    rows_of(vec![obj(vec![("status", Value::from_t(status))])]),
                ),
                (
                    "FROM memory",
                    rows_of(vec![obj(vec![
                        ("id", Value::from_t("memory:1")),
                        ("kind", Value::from_t("fact")),
                        ("title", Value::from_t("clamp cap")),
                        ("content", Value::from_t("regression row")),
                        ("status", Value::from_t("current")),
                        ("visibility", Value::from_t("team")),
                    ])]),
                ),
            ]));
            let svc =
                crate::search::SearchService::new(Some(fake), Some(crate::test_support::fake_ai()));
            let rows = svc
                .list_memories(
                    &crate::ActorContext::LOCAL,
                    MemoryListParams {
                        project_name: "repo:⟨ibis_assistant⟩".into(),
                        include_archived,
                        limit: 10,
                        ..Default::default()
                    },
                )
                .await
                .expect("repo status gate");
            assert_eq!(
                rows.len(),
                expected,
                "repo status={status} include_archived={include_archived}"
            );
        }
    }

    /// The Rust-side scope filter drops window rows outside the project —
    /// an empty scope yields zero hits even when the window is populated.
    #[tokio::test]
    async fn search_memory_project_scope_drops_out_of_scope_window_rows() {
        use crate::test_support::{fake_ai, obj, rows_of, FakeDb};
        use ibis_db::value::Value;

        let fake = std::sync::Arc::new(FakeDb::new(vec![
            ("SELECT VALUE id FROM memory", rows_of(vec![])),
            (
                "FROM memory",
                rows_of(vec![obj(vec![
                    ("id", Value::from_t("memory:other")),
                    ("kind", Value::from_t("fact")),
                    ("title", Value::from_t("clamp cap")),
                    ("content", Value::from_t("regression row")),
                    ("status", Value::from_t("current")),
                    ("visibility", Value::from_t("team")),
                    ("score", Value::from_t(0.9f64)),
                ])]),
            ),
        ]));
        let svc = crate::search::SearchService::new(Some(fake.clone()), Some(fake_ai()));
        let hits = svc
            .search_memory(
                &crate::ActorContext::LOCAL,
                MemorySearchParams {
                    project_name: "repo:⟨ibis_assistant⟩".into(),
                    query: "regression".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("scoped search");
        assert!(
            hits.is_empty(),
            "out-of-scope window rows must be dropped: {hits:?}"
        );
    }

    /// F4 §A.2: the explicit `all` marker means "every status" — the
    /// currentness predicate must disappear from the query instead of
    /// exact-matching the literal (which would silently return zero rows).
    #[tokio::test]
    async fn search_memory_all_marker_drops_the_currentness_predicate() {
        let (fake, svc) = search_service_with_one_memory();
        svc.search_memory(
            &crate::ActorContext::LOCAL,
            MemorySearchParams {
                query: "regression".into(),
                status: " ALL ".into(),
                ..Default::default()
            },
        )
        .await
        .expect("all marker accepted");
        let all_sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .clone()
            .iter()
            .rfind(|q| q.contains("FROM memory"))
            .cloned()
            .expect("memory query");
        assert!(
            !all_sql.contains("status = 'current'") && !all_sql.contains("$status_filter"),
            "the all marker must not constrain status: {all_sql}"
        );

        svc.search_memory(
            &crate::ActorContext::LOCAL,
            MemorySearchParams {
                query: "regression".into(),
                ..Default::default()
            },
        )
        .await
        .expect("default status");
        let default_sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .clone()
            .iter()
            .rfind(|q| q.contains("FROM memory"))
            .cloned()
            .expect("memory query");
        assert!(
            default_sql.contains("(status = 'current')"),
            "empty status keeps the currentness default: {default_sql}"
        );
    }

    /// Same `all` marker contract for the metadata browse (`memory_list`),
    /// where an explicit `current` must keep the currentness predicate.
    #[tokio::test]
    async fn list_memories_all_marker_drops_the_status_predicate() {
        let (fake, svc) = search_service_with_one_memory();
        svc.list_memories(
            &crate::ActorContext::LOCAL,
            MemoryListParams {
                status: "all".into(),
                ..Default::default()
            },
        )
        .await
        .expect("all marker accepted");
        let all_sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .clone()
            .iter()
            .rfind(|q| q.contains("FROM memory"))
            .cloned()
            .expect("memory query");
        assert!(
            !all_sql.contains("status =") && !all_sql.contains("status_filter"),
            "the all marker must not constrain status: {all_sql}"
        );

        svc.list_memories(
            &crate::ActorContext::LOCAL,
            MemoryListParams {
                status: "current".into(),
                ..Default::default()
            },
        )
        .await
        .expect("explicit current");
        let current_sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .clone()
            .iter()
            .rfind(|q| q.contains("FROM memory"))
            .cloned()
            .expect("memory query");
        assert!(
            current_sql.contains("(status = 'current')"),
            "explicit current keeps the currentness predicate: {current_sql}"
        );
    }

    /// F4 §A.4 residual closure: the browse projection carries the claim
    /// store marker (`store`) so the VSIX curation menu can pre-disable
    /// git-owned claims — they are indistinguishable without it.
    #[tokio::test]
    async fn list_memories_projects_the_store_marker() {
        let (fake, svc) = search_service_with_one_memory();
        svc.list_memories(&crate::ActorContext::LOCAL, MemoryListParams::default())
            .await
            .expect("browse");
        let sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .clone()
            .iter()
            .find(|q| q.contains("FROM memory"))
            .cloned()
            .expect("memory query");
        assert!(
            sql.contains("created_at, updated_at, store, details FROM memory"),
            "the store marker must ride the browse projection: {sql}"
        );
    }

    /// F4 §A.3: the `workstream` filter resolves the name via a bound
    /// lookup and filters through the `part_of_workstream` edge — edge
    /// direction pinned (`in` = memory, `out` = workstream).
    #[tokio::test]
    async fn list_memories_workstream_filter_resolves_the_name_and_pins_the_edge() {
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![
            (
                "FROM workstream",
                crate::test_support::rows_of(vec![crate::test_support::obj(vec![(
                    "id",
                    ibis_db::value::Value::from_t("workstream:⟨auth_refactor⟩"),
                )])]),
            ),
            ("FROM memory", crate::test_support::rows_of(vec![])),
        ]));
        let svc = crate::search::SearchService::new(
            Some(fake.clone()),
            Some(crate::test_support::fake_ai()),
        );
        svc.list_memories(
            &crate::ActorContext::LOCAL,
            MemoryListParams {
                workstream: "Auth Refactor".into(),
                ..Default::default()
            },
        )
        .await
        .expect("workstream name resolves");

        let lookup_sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .clone()
            .iter()
            .find(|q| q.contains("FROM workstream"))
            .cloned()
            .expect("name lookup query");
        assert!(
            lookup_sql.contains("string::lowercase(name OR '') = $ws_name"),
            "the name lookup binds a case-insensitive match: {lookup_sql}"
        );
        let vars = fake.smart_vars.lock().unwrap()[0].clone();
        assert_eq!(
            vars.get("ws_name"),
            Some(&ibis_db::value::Value::from_t("auth refactor")),
            "the user value rides a bound variable (F-002)"
        );

        let memory_sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .clone()
            .iter()
            .rfind(|q| q.contains("FROM memory"))
            .cloned()
            .expect("memory query");
        assert!(
            memory_sql.contains(
                "id IN (SELECT VALUE in FROM part_of_workstream WHERE out = workstream:⟨auth_refactor⟩)"
            ),
            "edge direction pinned (in = memory, out = workstream): {memory_sql}"
        );
    }

    /// An explicit workstream id skips the name lookup; bare keys normalize
    /// to the canonical wrapped form.
    #[tokio::test]
    async fn list_memories_workstream_id_skips_the_name_lookup() {
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![(
            "FROM memory",
            crate::test_support::rows_of(vec![]),
        )]));
        let svc = crate::search::SearchService::new(
            Some(fake.clone()),
            Some(crate::test_support::fake_ai()),
        );
        svc.list_memories(
            &crate::ActorContext::LOCAL,
            MemoryListParams {
                workstream: "workstream:auth".into(),
                ..Default::default()
            },
        )
        .await
        .expect("workstream id accepted");

        assert!(
            !fake
                .calls()
                .iter()
                .any(|q| q.contains("FROM workstream WHERE")),
            "explicit ids must not pay a lookup query"
        );
        let memory_sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .clone()
            .iter()
            .rfind(|q| q.contains("FROM memory"))
            .cloned()
            .expect("memory query");
        assert!(
            memory_sql.contains("WHERE out = workstream:⟨auth⟩"),
            "bare record keys wrap before interpolation: {memory_sql}"
        );
    }

    /// An unknown workstream name errors so browse roots get the feedback
    /// instead of a silently empty list.
    #[tokio::test]
    async fn list_memories_unknown_workstream_name_errors() {
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![(
            "FROM workstream",
            crate::test_support::rows_of(vec![]),
        )]));
        let svc =
            crate::search::SearchService::new(Some(fake), Some(crate::test_support::fake_ai()));
        let err = svc
            .list_memories(
                &crate::ActorContext::LOCAL,
                MemoryListParams {
                    workstream: "ghost".into(),
                    ..Default::default()
                },
            )
            .await
            .expect_err("unknown workstream");
        assert!(
            err.to_string().contains("workstream not found"),
            "error names the miss: {err}"
        );
    }

    // --- C7: structured details ---------------------------------------------

    /// C7: the semantic search applies scalar details filters as bound
    /// equality predicates on the structured field.
    #[tokio::test]
    async fn search_memory_filters_on_details() {
        use crate::test_support::{fake_ai, rows_of, FakeDb};
        use ibis_db::value::Value;
        let fake = std::sync::Arc::new(FakeDb::new(vec![("FROM memory", rows_of(vec![]))]));
        let svc = crate::search::SearchService::new(Some(fake.clone()), Some(fake_ai()));
        let mut details = serde_json::Map::new();
        details.insert("scope".into(), serde_json::json!("billing"));
        svc.search_memory(
            &crate::ActorContext::LOCAL,
            MemorySearchParams {
                query: "q".into(),
                details,
                ..Default::default()
            },
        )
        .await
        .expect("search");
        let calls = fake.smart_calls.lock().unwrap().clone();
        let idx = calls
            .iter()
            .position(|q| q.contains("FROM memory"))
            .expect("memory query");
        assert!(
            calls[idx].contains("details.scope = $det_0"),
            "details filter rides the WHERE clause: {}",
            calls[idx]
        );
        let vars = fake.smart_vars.lock().unwrap();
        assert!(
            vars[idx]
                .values()
                .any(|v| matches!(v, Value::String(s) if s == "billing")),
            "the filter value binds (F-002)"
        );
    }

    /// C7: details filter keys become field paths — unsafe keys are rejected
    /// before any query runs.
    #[tokio::test]
    async fn search_memory_rejects_unsafe_details_filter_keys() {
        use crate::test_support::{fake_ai, FakeDb};
        let fake = std::sync::Arc::new(FakeDb::default());
        let svc = crate::search::SearchService::new(Some(fake), Some(fake_ai()));
        let mut details = serde_json::Map::new();
        details.insert("bad key".into(), serde_json::json!("x"));
        let err = svc
            .search_memory(
                &crate::ActorContext::LOCAL,
                MemorySearchParams {
                    query: "q".into(),
                    details,
                    ..Default::default()
                },
            )
            .await
            .expect_err("unsafe key");
        assert!(err.to_string().contains("A-Za-z0-9_"), "{err}");
    }

    fn update_service(
        kind: &str,
    ) -> (
        std::sync::Arc<crate::test_support::FakeDb>,
        crate::search::SearchService,
    ) {
        use crate::test_support::{fake_ai, obj, rows_of, FakeDb};
        use ibis_db::value::Value;
        let fake = std::sync::Arc::new(FakeDb::new(vec![(
            "SELECT * FROM memory:mem_1",
            rows_of(vec![obj(vec![
                ("id", Value::from_t("memory:mem_1")),
                ("kind", Value::from_t(kind)),
                ("content", Value::from_t("body")),
                ("status", Value::from_t("current")),
                ("visibility", Value::from_t("team")),
                ("owner", Value::from_t("unknown")),
            ])]),
        )]));
        (
            fake.clone(),
            crate::search::SearchService::new(Some(fake), Some(fake_ai())),
        )
    }

    /// C7: `memory_update` validates the details patch against the memory's
    /// current kind (strict) and merges keys with null-clears (warn).
    #[tokio::test]
    async fn update_memory_patches_details_and_validates_strictly() {
        let (_fake, mut svc) = update_service("decision");
        svc.schema_enforcement = details::SchemaEnforcement::Strict;
        let err = svc
            .update_memory(
                &crate::ActorContext::LOCAL,
                MemoryUpdateParams {
                    id: "memory:mem_1".into(),
                    details: Some(serde_json::json!({"tradeoffs": "x"})),
                    ..Default::default()
                },
            )
            .await
            .expect_err("missing scope");
        assert!(err.to_string().contains("scope"), "{err}");

        let (fake2, svc2) = update_service("decision");
        svc2.update_memory(
            &crate::ActorContext::LOCAL,
            MemoryUpdateParams {
                id: "memory:mem_1".into(),
                details: Some(serde_json::json!({"scope": "billing", "tradeoffs": null})),
                ..Default::default()
            },
        )
        .await
        .expect("warn accepts + patch");
        let sql = fake2
            .smart_calls
            .lock()
            .unwrap()
            .clone()
            .into_iter()
            .find(|q| q.contains("UPDATE memory:mem_1"))
            .expect("update sql");
        assert!(sql.contains("details.scope = $det_0"), "{sql}");
        assert!(sql.contains("details.tradeoffs = NONE"), "{sql}");
    }

    #[test]
    fn memory_dynamics_decode_is_additive_and_backward_compatible() {
        use ibis_db::value::{Object, Value};

        fn row(pairs: Vec<(&str, Value)>) -> Object {
            let mut object = Object::new();
            for (key, value) in pairs {
                object.insert(key.to_string(), value);
            }
            object
        }

        // Legacy projection (no dynamics field): payload stays unchanged.
        let legacy = memory_from_row(&row(vec![
            ("id", Value::from_t("memory:1")),
            ("kind", Value::from_t("fact")),
            ("content", Value::from_t("plain")),
            ("status", Value::from_t("current")),
            ("visibility", Value::from_t("team")),
        ]));
        assert_eq!(legacy.memory_tier, "");
        assert_eq!(legacy.dynamics, None);
        let json = serde_json::to_value(&legacy).expect("serialize legacy");
        assert!(json.get("memory_tier").is_none());
        assert!(json.get("dynamics").is_none());

        // Projected dynamics: DDL defaults + projected values, tier at the top.
        let projected = memory_from_row(&row(vec![
            ("id", Value::from_t("memory:2")),
            ("kind", Value::from_t("decision")),
            ("content", Value::from_t("with dynamics")),
            ("status", Value::from_t("current")),
            ("visibility", Value::from_t("team")),
            ("memory_tier", Value::from_t("slow")),
            ("surprise_score", Value::from_t(0.7f64)),
            ("momentum_acc", Value::from_t(0.4f64)),
            ("access_count", Value::from_t(3i64)),
            ("pinned", Value::from_t(true)),
        ]));
        assert_eq!(projected.memory_tier, "slow");
        let dynamics = projected.dynamics.as_ref().expect("dynamics block");
        assert_eq!(dynamics.surprise_score, Some(0.7));
        assert_eq!(dynamics.momentum_acc, 0.4);
        assert_eq!(dynamics.access_count, 3);
        assert!(dynamics.pinned);
        // DDL defaults for the fields the query did not project.
        assert_eq!(dynamics.residual_surprise, 1.0);
        assert_eq!(dynamics.relevance_weight, 1.0);
        assert_eq!(dynamics.decay_rate, 0.02);

        let json = serde_json::to_value(&projected).expect("serialize projected");
        assert_eq!(json["memory_tier"], "slow");
        assert_eq!(json["dynamics"]["access_count"], 3);
        assert!(json["dynamics"].get("last_accessed_at").is_none());

        // Old JSON payloads (pre-WQ-9) still deserialize into `Memory`.
        let old: Memory = serde_json::from_value(serde_json::json!({
            "id": "memory:3",
            "kind": "fact",
            "content": "old payload",
            "status": "current",
            "confidence": 0.5,
            "visibility": "team"
        }))
        .expect("legacy json");
        assert_eq!(old.memory_tier, "");
        assert_eq!(old.dynamics, None);
    }

    // --- WQ-12 T1.3: review filter + promotion ------------------------------

    fn memory_row_with_review(id: &str, review: &str) -> ibis_db::value::Value {
        use ibis_db::value::Value;
        let mut details = ibis_db::value::Object::new();
        if !review.is_empty() {
            details.insert("review".to_string(), Value::String(review.to_string()));
        }
        crate::test_support::obj(vec![
            ("id", Value::from_t(id)),
            ("kind", Value::from_t("decision")),
            ("title", Value::from_t("review row")),
            ("content", Value::from_t("durable content")),
            ("status", Value::from_t("current")),
            ("visibility", Value::from_t("team")),
            ("owner", Value::from_t("unknown")),
            ("confidence", Value::from_t(0.9f64)),
            ("details", Value::Object(details)),
        ])
    }

    /// WQ-12 F5: a review row carrying the extractor's two evidence forms.
    fn memory_row_with_evidence(
        id: &str,
        review: &str,
        flat: &[&str],
        structured_json: Option<&str>,
    ) -> ibis_db::value::Value {
        use ibis_db::value::Value;
        let mut details = ibis_db::value::Object::new();
        if !review.is_empty() {
            details.insert("review".to_string(), Value::String(review.to_string()));
        }
        details.insert(
            "evidence".to_string(),
            Value::from_t(
                flat.iter()
                    .map(|item| Value::from_t(*item))
                    .collect::<Vec<_>>(),
            ),
        );
        if let Some(raw) = structured_json {
            details.insert("evidence_json".to_string(), Value::String(raw.to_string()));
        }
        crate::test_support::obj(vec![
            ("id", Value::from_t(id)),
            ("kind", Value::from_t("decision")),
            ("title", Value::from_t("evidence row")),
            ("content", Value::from_t("durable content")),
            ("status", Value::from_t("current")),
            ("visibility", Value::from_t("team")),
            ("owner", Value::from_t("unknown")),
            ("confidence", Value::from_t(0.9f64)),
            ("details", Value::Object(details)),
        ])
    }

    /// Adds review metadata to a row built by [`memory_row_with_evidence`].
    fn with_review_metadata(
        mut row: ibis_db::value::Value,
        note: &str,
        reviewed_by: &str,
    ) -> ibis_db::value::Value {
        use ibis_db::value::Value;
        if let Value::Object(map) = &mut row {
            if let Some(Value::Object(details)) = map.get_mut("details") {
                if !note.is_empty() {
                    details.insert("review_note".to_string(), Value::String(note.to_string()));
                }
                if !reviewed_by.is_empty() {
                    details.insert(
                        "reviewed_by".to_string(),
                        Value::String(reviewed_by.to_string()),
                    );
                }
            }
        }
        row
    }

    fn review_service(
        rows: Vec<ibis_db::value::Value>,
    ) -> (
        std::sync::Arc<crate::test_support::FakeDb>,
        crate::search::SearchService,
    ) {
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![(
            "FROM memory",
            crate::test_support::rows_of(rows),
        )]));
        let svc = crate::search::SearchService::new(
            Some(fake.clone()),
            Some(crate::test_support::fake_ai()),
        );
        (fake, svc)
    }

    #[tokio::test]
    async fn search_memory_default_hides_pending_and_the_queue_sees_only_pending() {
        let (fake, svc) = review_service(vec![
            memory_row_with_review("memory:pending", "pending"),
            memory_row_with_review("memory:accepted", "accepted"),
            memory_row_with_review("memory:legacy", ""),
        ]);

        let default = svc
            .search_memory(
                &crate::ActorContext::LOCAL,
                MemorySearchParams {
                    query: "q".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("default search");
        assert_eq!(
            default.len(),
            2,
            "pending is hidden by default: {default:?}"
        );
        assert!(default.iter().all(|memory| memory.id != "memory:pending"));
        let sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .iter()
            .rfind(|q| q.contains("FROM memory"))
            .cloned()
            .expect("memory query");
        assert!(
            sql.contains("details.review != 'pending'"),
            "the default predicate rides the query: {sql}"
        );

        let queue = svc
            .search_memory(
                &crate::ActorContext::LOCAL,
                MemorySearchParams {
                    query: "q".into(),
                    review: "pending".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("queue search");
        assert_eq!(queue.len(), 1, "the queue sees only pending: {queue:?}");
        assert_eq!(queue[0].id, "memory:pending");

        let all = svc
            .search_memory(
                &crate::ActorContext::LOCAL,
                MemorySearchParams {
                    query: "q".into(),
                    review: "all".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("unfiltered search");
        assert_eq!(all.len(), 3, "review=all is the unfiltered browse");
    }

    /// WQ-9 T3.2: enforce+retrieval fuses BM25, applies the dynamics weight
    /// and the one-hop spreading, and marks the row `decay_applied`.
    #[tokio::test]
    async fn search_memory_enforce_fuses_bm25_dynamics_and_spreading() {
        use crate::memory::dynamics::{DynamicsMode, DynamicsSettings};
        use crate::test_support::{fake_ai, obj, rows_of, FakeDb};
        use ibis_db::value::Value;

        let now = chrono::Utc::now().to_rfc3339();
        let old = (chrono::Utc::now() - chrono::Duration::days(1_000)).to_rfc3339();
        let row = |id: &str, created: &str, tier: &str, momentum: f64, score: f64| {
            obj(vec![
                ("id", Value::from_t(id)),
                ("kind", Value::from_t("fact")),
                ("title", Value::from_t(id)),
                ("content", Value::from_t("body")),
                ("status", Value::from_t("current")),
                ("visibility", Value::from_t("team")),
                ("owner", Value::from_t("unknown")),
                ("created_at", Value::from_t(created)),
                ("memory_tier", Value::from_t(tier)),
                ("momentum_acc", Value::from_t(momentum)),
                ("relevance_weight", Value::from_t(1.0)),
                ("decay_rate", Value::from_t(0.02)),
                ("access_count", Value::from_t(0)),
                ("pinned", Value::from_t(false)),
                ("structural_state", Value::from_t("valid")),
                ("score", Value::from_t(score)),
            ])
        };
        let fake = std::sync::Arc::new(FakeDb::new(vec![
            (
                "ORDER BY vector::distance::cosine",
                rows_of(vec![
                    row("memory:a", &now, "slow", 0.5, 0.9),
                    row("memory:b", &old, "fast", 0.0, 0.8),
                ]),
            ),
            (
                "title @1@",
                rows_of(vec![obj(vec![
                    ("id", Value::from_t("memory:a")),
                    ("score", Value::from_t(10.0)),
                ])]),
            ),
            (
                "content @1@",
                rows_of(vec![obj(vec![
                    ("id", Value::from_t("memory:a")),
                    ("score", Value::from_t(5.0)),
                ])]),
            ),
            (
                "FROM co_activated",
                rows_of(vec![obj(vec![
                    ("id", Value::from_t("co_activated:edge")),
                    ("in", Value::from_t("memory:a")),
                    ("out", Value::from_t("memory:b")),
                    ("synaptic_weight", Value::from_t(1.0)),
                    ("glial_trace", Value::from_t(0.0)),
                ])]),
            ),
        ]));
        let mut svc = crate::search::SearchService::new(Some(fake), Some(fake_ai()));
        svc.dynamics = DynamicsSettings {
            enabled: true,
            mode: DynamicsMode::Enforce,
            retrieval: true,
            ..DynamicsSettings::default()
        };
        let hits = svc
            .search_memory(
                &crate::ActorContext::LOCAL,
                MemorySearchParams {
                    query: "q".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("hybrid search");
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].id, "memory:a", "fresh slow + BM25 + spreading wins");
        assert!(hits[0].decay_applied);
        assert!(hits[1].decay_applied);
        assert!(hits[0].score > hits[1].score, "{hits:?}");
    }

    #[tokio::test]
    async fn search_memory_explicit_details_review_filter_wins() {
        let (fake, svc) = review_service(vec![memory_row_with_review("memory:pending", "pending")]);
        let mut details = serde_json::Map::new();
        details.insert("review".into(), serde_json::json!("pending"));
        let hits = svc
            .search_memory(
                &crate::ActorContext::LOCAL,
                MemorySearchParams {
                    query: "q".into(),
                    details,
                    ..Default::default()
                },
            )
            .await
            .expect("explicit details filter");
        assert_eq!(hits.len(), 1);
        let sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .iter()
            .rfind(|q| q.contains("FROM memory"))
            .cloned()
            .expect("memory query");
        assert!(
            sql.contains("details.review = $det_0"),
            "the explicit filter is bound: {sql}"
        );
        assert!(
            !sql.contains("details.review != 'pending'"),
            "the default predicate must not contradict the explicit filter: {sql}"
        );
    }

    #[tokio::test]
    async fn list_memories_default_hides_pending_and_review_pending_is_the_queue() {
        let (fake, svc) = review_service(vec![
            memory_row_with_review("memory:pending", "pending"),
            memory_row_with_review("memory:accepted", "accepted"),
        ]);
        let default = svc
            .list_memories(&crate::ActorContext::LOCAL, MemoryListParams::default())
            .await
            .expect("default browse");
        assert_eq!(default.len(), 1, "pending is hidden: {default:?}");
        assert_eq!(default[0].id, "memory:accepted");

        let queue = svc
            .list_memories(
                &crate::ActorContext::LOCAL,
                MemoryListParams {
                    review: "pending".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("review queue");
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id, "memory:pending");
        let sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .iter()
            .rfind(|q| q.contains("FROM memory"))
            .cloned()
            .expect("memory query");
        assert!(sql.contains("details.review = 'pending'"), "{sql}");
    }

    #[tokio::test]
    async fn review_memory_accept_is_idempotent_and_records_the_reviewer() {
        let pending = memory_row_with_review("memory:mem_1", "pending");
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![
            (
                "SELECT * FROM memory:mem_1",
                crate::test_support::rows_of(vec![pending]),
            ),
            ("UPDATE memory:mem_1", ibis_db::value::Value::None),
        ]));
        let svc = crate::search::SearchService::new(
            Some(fake.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let first = svc
            .review_memory(
                &crate::ActorContext::LOCAL,
                "memory:mem_1",
                ReviewAction::Accept,
                "checked against the ADR",
                "docs/adr/0001.md",
                None,
                "alice",
            )
            .await
            .expect("accept");
        assert!(first.changed);
        assert_eq!(first.review, "accepted");
        assert_eq!(first.status, "current");
        assert_eq!(first.reviewed_by, "alice");
        let sql = fake
            .smart_calls
            .lock()
            .unwrap()
            .iter()
            .find(|q| q.starts_with("UPDATE memory:mem_1"))
            .cloned()
            .expect("review update");
        assert!(sql.contains("details.review = $review"), "{sql}");
        assert!(sql.contains("details.reviewed_by = $reviewer"), "{sql}");
        assert!(sql.contains("details.review_note = $note"), "{sql}");
        assert!(sql.contains("details.review_evidence = $evidence"), "{sql}");

        // A row already accepted is an idempotent no-op: no UPDATE is issued.
        let accepted = memory_row_with_review("memory:mem_1", "accepted");
        let fake2 = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![(
            "SELECT * FROM memory:mem_1",
            crate::test_support::rows_of(vec![accepted]),
        )]));
        let svc2 = crate::search::SearchService::new(
            Some(fake2.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let replay = svc2
            .review_memory(
                &crate::ActorContext::LOCAL,
                "memory:mem_1",
                ReviewAction::Accept,
                "",
                "",
                None,
                "alice",
            )
            .await
            .expect("idempotent accept");
        assert!(!replay.changed);
        assert!(
            fake2
                .smart_calls
                .lock()
                .unwrap()
                .iter()
                .all(|q| !q.starts_with("UPDATE")),
            "a replay must not issue an UPDATE"
        );
    }

    /// The bound vars of the first UPDATE whose SQL starts with `prefix`.
    fn review_update_vars(
        fake: &crate::test_support::FakeDb,
        prefix: &str,
    ) -> ibis_db::executor::Vars {
        let calls = fake.smart_calls.lock().unwrap();
        let vars = fake.smart_vars.lock().unwrap();
        let index = calls
            .iter()
            .position(|query| query.starts_with(prefix))
            .unwrap_or_else(|| panic!("no update starting with {prefix}: {calls:?}"));
        vars[index].clone()
    }

    #[tokio::test]
    async fn review_memory_accept_appends_structured_evidence_once() {
        use ibis_db::value::Value;
        let pending = memory_row_with_evidence(
            "memory:mem_evidence",
            "pending",
            &["test: existing"],
            Some("[{\"kind\":\"test\",\"ref\":\"existing\",\"excerpt\":\"\"}]"),
        );
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![
            (
                "SELECT * FROM memory:mem_evidence",
                crate::test_support::rows_of(vec![pending]),
            ),
            ("UPDATE memory:mem_evidence", Value::None),
        ]));
        let svc = crate::search::SearchService::new(
            Some(fake.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let first = svc
            .review_memory(
                &crate::ActorContext::LOCAL,
                "memory:mem_evidence",
                ReviewAction::Accept,
                "checked against the ADR",
                "docs/adr/0007.md",
                None,
                "alice",
            )
            .await
            .expect("accept");
        assert!(first.changed);
        assert_eq!(first.evidence_count, 2, "extractor + human evidence");

        let vars = review_update_vars(&fake, "UPDATE memory:mem_evidence");
        assert_eq!(
            vars.get("evidence"),
            Some(&Value::String("docs/adr/0007.md".to_string())),
            "review_evidence stays the last human reference"
        );
        let flat = vars.get("evidence_list").expect("evidence_list binding");
        let Value::Array(flat) = flat else {
            panic!("evidence_list must be an array: {flat:?}");
        };
        assert_eq!(flat.len(), 2);
        assert_eq!(flat[1], Value::String("human:docs/adr/0007.md".into()));

        let raw = match vars.get("evidence_json").expect("evidence_json binding") {
            Value::String(raw) => raw.clone(),
            other => panic!("the string shape must be preserved: {other:?}"),
        };
        let structured: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        let items = structured.as_array().expect("array");
        assert_eq!(items.len(), 2);
        assert_eq!(items[1]["kind"], "human");
        assert_eq!(items[1]["ref"], "docs/adr/0007.md");
        assert!(items[1]["at"].as_str().is_some_and(|at| !at.is_empty()));

        // A replay on an already-accepted row is a no-op: no UPDATE.
        let accepted = memory_row_with_evidence(
            "memory:mem_evidence",
            "accepted",
            &["test: existing", "human:docs/adr/0007.md"],
            Some(
                "[{\"kind\":\"test\",\"ref\":\"existing\",\"excerpt\":\"\"},\
                {\"kind\":\"human\",\"ref\":\"docs/adr/0007.md\",\"excerpt\":\"\"}]",
            ),
        );
        let fake_replay = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![(
            "SELECT * FROM memory:mem_evidence",
            crate::test_support::rows_of(vec![accepted.clone()]),
        )]));
        let svc_replay = crate::search::SearchService::new(
            Some(fake_replay.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let replay = svc_replay
            .review_memory(
                &crate::ActorContext::LOCAL,
                "memory:mem_evidence",
                ReviewAction::Accept,
                "",
                "docs/adr/0007.md",
                None,
                "alice",
            )
            .await
            .expect("idempotent accept");
        assert!(!replay.changed);
        assert_eq!(replay.evidence_count, 2);
        assert!(
            fake_replay
                .smart_calls
                .lock()
                .unwrap()
                .iter()
                .all(|query| !query.starts_with("UPDATE")),
            "a replay must not issue an UPDATE"
        );

        // A different reference on a later accept appends exactly once.
        let fake_new = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![
            (
                "SELECT * FROM memory:mem_evidence",
                crate::test_support::rows_of(vec![accepted]),
            ),
            ("UPDATE memory:mem_evidence", Value::None),
        ]));
        let svc_new = crate::search::SearchService::new(
            Some(fake_new.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let later = svc_new
            .review_memory(
                &crate::ActorContext::LOCAL,
                "memory:mem_evidence",
                ReviewAction::Accept,
                "",
                "test: live_review_evidence",
                None,
                "alice",
            )
            .await
            .expect("later accept");
        assert!(later.changed);
        assert_eq!(later.evidence_count, 3);
        let vars = review_update_vars(&fake_new, "UPDATE memory:mem_evidence");
        let Value::Array(flat) = vars.get("evidence_list").expect("evidence_list") else {
            panic!("evidence_list must be an array");
        };
        assert_eq!(flat.len(), 3);
    }

    #[tokio::test]
    async fn review_memory_accept_redacts_secret_evidence() {
        use ibis_db::value::Value;
        let pending = memory_row_with_review("memory:mem_secret", "pending");
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![
            (
                "SELECT * FROM memory:mem_secret",
                crate::test_support::rows_of(vec![pending]),
            ),
            ("UPDATE memory:mem_secret", Value::None),
        ]));
        let svc = crate::search::SearchService::new(
            Some(fake.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let outcome = svc
            .review_memory(
                &crate::ActorContext::LOCAL,
                "memory:mem_secret",
                ReviewAction::Accept,
                "",
                "sk-proj-1234567890abcdefghijklmnop",
                None,
                "alice",
            )
            .await
            .expect("accept");
        assert!(outcome.changed);
        assert_eq!(outcome.evidence_count, 1);

        let vars = review_update_vars(&fake, "UPDATE memory:mem_secret");
        let stored = match vars.get("evidence").expect("review_evidence") {
            Value::String(stored) => stored.clone(),
            other => panic!("review_evidence must be a string: {other:?}"),
        };
        assert!(
            !stored.contains("1234567890abcdefghijklmnop"),
            "the secret must not reach review_evidence: {stored}"
        );
        assert!(stored.contains("[REDACTED"), "{stored}");
        let raw = match vars.get("evidence_json").expect("evidence_json") {
            Value::String(raw) => raw.clone(),
            other => panic!("evidence_json must stay a string: {other:?}"),
        };
        assert!(
            !raw.contains("1234567890abcdefghijklmnop"),
            "the secret must not reach evidence_json: {raw}"
        );
        let flat = format!("{:?}", vars.get("evidence_list").expect("evidence_list"));
        assert!(
            !flat.contains("1234567890abcdefghijklmnop"),
            "the secret must not reach evidence: {flat}"
        );
    }

    #[tokio::test]
    async fn review_memory_archive_does_not_append_evidence() {
        use ibis_db::value::Value;
        let pending = memory_row_with_evidence(
            "memory:mem_archive",
            "pending",
            &["test: existing"],
            Some("[{\"kind\":\"test\",\"ref\":\"existing\",\"excerpt\":\"\"}]"),
        );
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![
            (
                "SELECT * FROM memory:mem_archive",
                crate::test_support::rows_of(vec![pending]),
            ),
            ("UPDATE memory:mem_archive", Value::None),
        ]));
        let svc = crate::search::SearchService::new(
            Some(fake.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let archived = svc
            .review_memory(
                &crate::ActorContext::LOCAL,
                "memory:mem_archive",
                ReviewAction::Archive,
                "obsolete",
                "docs/should-not-land.md",
                None,
                "alice",
            )
            .await
            .expect("archive");
        assert!(archived.changed);
        assert_eq!(archived.evidence_count, 1, "archive never grows evidence");

        let vars = review_update_vars(&fake, "UPDATE memory:mem_archive");
        for key in ["evidence_list", "evidence_json", "evidence"] {
            assert!(
                !vars.contains_key(key),
                "archive must not bind {key}: {vars:?}"
            );
        }
        let calls = fake.smart_calls.lock().unwrap();
        let sql = calls
            .iter()
            .find(|query| query.starts_with("UPDATE memory:mem_archive"))
            .expect("archive update");
        assert!(!sql.contains("details.evidence"), "{sql}");
        assert!(!sql.contains("details.review_evidence"), "{sql}");
    }

    #[tokio::test]
    async fn promote_memory_appends_evidence_and_reports_the_post_write_count() {
        use ibis_db::value::Value;
        let pending = memory_row_with_evidence(
            "memory:mem_promote",
            "pending",
            &["test: existing"],
            Some("[{\"kind\":\"test\",\"ref\":\"existing\",\"excerpt\":\"\"}]"),
        );
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![
            (
                "SELECT * FROM memory:mem_promote",
                crate::test_support::rows_of(vec![pending]),
            ),
            ("UPDATE memory:mem_promote", Value::None),
        ]));
        let svc = crate::search::SearchService::new(
            Some(fake.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let promoted = svc
            .promote_memory(
                &crate::ActorContext::LOCAL,
                MemoryPromoteParams {
                    id: "memory:mem_promote".into(),
                    confidence: Some(0.8),
                    evidence: "test: auth_flow".into(),
                    actor: "alice".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("promotion");
        assert!(promoted.changed);
        assert_eq!(promoted.evidence_count, 2, "post-write count");
        let vars = review_update_vars(&fake, "UPDATE memory:mem_promote");
        let Value::Array(flat) = vars.get("evidence_list").expect("evidence_list") else {
            panic!("evidence_list must be an array");
        };
        assert_eq!(flat.len(), 2);
        assert_eq!(flat[1], Value::String("human:test: auth_flow".into()));
        let raw = match vars.get("evidence_json").expect("evidence_json") {
            Value::String(raw) => raw.clone(),
            other => panic!("evidence_json must stay a string: {other:?}"),
        };
        let structured: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(structured.as_array().expect("array").len(), 2);

        // Replay: the real post-write shape carries both forms, so the same
        // reference is a true no-op and the stored count is unchanged.
        let accepted = memory_row_with_evidence(
            "memory:mem_promote",
            "accepted",
            &["test: existing", "human:test: auth_flow"],
            Some(
                "[{\"kind\":\"test\",\"ref\":\"existing\",\"excerpt\":\"\"},\
                {\"kind\":\"human\",\"ref\":\"test: auth_flow\",\"excerpt\":\"\"}]",
            ),
        );
        let fake_replay = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![(
            "SELECT * FROM memory:mem_promote",
            crate::test_support::rows_of(vec![accepted]),
        )]));
        let svc_replay = crate::search::SearchService::new(
            Some(fake_replay.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let replay = svc_replay
            .promote_memory(
                &crate::ActorContext::LOCAL,
                MemoryPromoteParams {
                    id: "memory:mem_promote".into(),
                    confidence: Some(0.8),
                    evidence: "test: auth_flow".into(),
                    actor: "alice".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("idempotent promotion");
        assert!(!replay.changed);
        assert_eq!(replay.evidence_count, 2);
        assert!(
            fake_replay
                .smart_calls
                .lock()
                .unwrap()
                .iter()
                .all(|query| !query.starts_with("UPDATE")),
            "a replay must not issue an UPDATE"
        );

        // Empty evidence keeps the historical accepted-row early return.
        let empty = svc_replay
            .promote_memory(
                &crate::ActorContext::LOCAL,
                MemoryPromoteParams {
                    id: "memory:mem_promote".into(),
                    actor: "alice".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("empty-evidence promotion");
        assert!(!empty.changed);
        assert_eq!(empty.evidence_count, 2);
        assert!(
            empty.reviewed_by.is_empty(),
            "the empty-evidence early return does not resolve a reviewer"
        );
        assert!(
            fake_replay
                .smart_calls
                .lock()
                .unwrap()
                .iter()
                .all(|query| !query.starts_with("UPDATE")),
            "empty evidence must not issue an UPDATE"
        );
    }

    #[tokio::test]
    async fn promote_memory_appends_new_evidence_on_an_accepted_row() {
        use ibis_db::value::Value;
        let accepted = with_review_metadata(
            memory_row_with_evidence(
                "memory:mem_accepted",
                "accepted",
                &["test: existing", "human:test: first"],
                Some(
                    "[{\"kind\":\"test\",\"ref\":\"existing\",\"excerpt\":\"\"},\
                    {\"kind\":\"human\",\"ref\":\"test: first\",\"excerpt\":\"\"}]",
                ),
            ),
            "original note",
            "bob",
        );
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![
            (
                "SELECT * FROM memory:mem_accepted",
                crate::test_support::rows_of(vec![accepted]),
            ),
            ("UPDATE memory:mem_accepted", Value::None),
        ]));
        let svc = crate::search::SearchService::new(
            Some(fake.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let promoted = svc
            .promote_memory(
                &crate::ActorContext::LOCAL,
                MemoryPromoteParams {
                    id: "memory:mem_accepted".into(),
                    // Ignored on the accepted path: the stored confidence is
                    // neither re-validated nor rewritten.
                    confidence: Some(0.99),
                    reason: "owner added a second reference".into(),
                    evidence: "test: second".into(),
                    actor: "alice".into(),
                },
            )
            .await
            .expect("accepted-row append");
        assert!(promoted.changed);
        assert_eq!(promoted.confidence, 0.9, "stored confidence is untouched");
        assert_eq!(promoted.evidence_count, 3);
        assert_eq!(promoted.reviewed_by, "alice");

        let vars = review_update_vars(&fake, "UPDATE memory:mem_accepted");
        assert!(
            !vars.contains_key("confidence"),
            "the accepted path never rewrites confidence"
        );
        assert_eq!(
            vars.get("note"),
            Some(&Value::String("owner added a second reference".to_string())),
            "the reason updates the review note"
        );
        let Value::Array(flat) = vars.get("evidence_list").expect("evidence_list") else {
            panic!("evidence_list must be an array");
        };
        assert_eq!(flat.len(), 3);
        assert_eq!(flat[2], Value::String("human:test: second".into()));
        let raw = match vars.get("evidence_json").expect("evidence_json") {
            Value::String(raw) => raw.clone(),
            other => panic!("evidence_json must stay a string: {other:?}"),
        };
        let structured: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        let items = structured.as_array().expect("array");
        assert_eq!(items.len(), 3);
        assert_eq!(items[2]["kind"], "human");
        assert_eq!(items[2]["ref"], "test: second");

        // Replay of the new reference is a true no-op on the post-write shape.
        let accepted_after = with_review_metadata(
            memory_row_with_evidence(
                "memory:mem_accepted",
                "accepted",
                &["test: existing", "human:test: first", "human:test: second"],
                Some(
                    "[{\"kind\":\"test\",\"ref\":\"existing\",\"excerpt\":\"\"},\
                    {\"kind\":\"human\",\"ref\":\"test: first\",\"excerpt\":\"\"},\
                    {\"kind\":\"human\",\"ref\":\"test: second\",\"excerpt\":\"\"}]",
                ),
            ),
            "owner added a second reference",
            "alice",
        );
        let fake_replay = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![(
            "SELECT * FROM memory:mem_accepted",
            crate::test_support::rows_of(vec![accepted_after]),
        )]));
        let svc_replay = crate::search::SearchService::new(
            Some(fake_replay.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let replay = svc_replay
            .promote_memory(
                &crate::ActorContext::LOCAL,
                MemoryPromoteParams {
                    id: "memory:mem_accepted".into(),
                    reason: "owner added a second reference".into(),
                    evidence: "test: second".into(),
                    actor: "alice".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("accepted-row replay");
        assert!(!replay.changed);
        assert_eq!(replay.evidence_count, 3);
        assert!(
            fake_replay
                .smart_calls
                .lock()
                .unwrap()
                .iter()
                .all(|query| !query.starts_with("UPDATE")),
            "a replay must not issue an UPDATE"
        );
    }

    #[tokio::test]
    async fn promote_memory_repairs_a_flat_only_accepted_row_once() {
        use ibis_db::value::Value;
        // Legacy accepted row: only the flat form exists.
        let accepted = memory_row_with_evidence(
            "memory:mem_flat",
            "accepted",
            &["test: existing", "human:test: first"],
            None,
        );
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![
            (
                "SELECT * FROM memory:mem_flat",
                crate::test_support::rows_of(vec![accepted]),
            ),
            ("UPDATE memory:mem_flat", Value::None),
        ]));
        let svc = crate::search::SearchService::new(
            Some(fake.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let first = svc
            .promote_memory(
                &crate::ActorContext::LOCAL,
                MemoryPromoteParams {
                    id: "memory:mem_flat".into(),
                    evidence: "test: first".into(),
                    actor: "alice".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("first append repairs evidence_json");
        assert!(first.changed, "the missing evidence_json is repaired");
        assert_eq!(first.evidence_count, 2);

        let vars = review_update_vars(&fake, "UPDATE memory:mem_flat");
        let raw = match vars.get("evidence_json").expect("evidence_json") {
            Value::String(raw) => raw.clone(),
            other => panic!("evidence_json must stay a string: {other:?}"),
        };
        let structured: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        let items = structured.as_array().expect("array");
        assert_eq!(
            items.len(),
            1,
            "only the human entry is synthesized; the flat form carries the extractor entry"
        );
        assert_eq!(items[0]["ref"], "test: first");

        // Once repaired, the same reference is a true no-op.
        let repaired = memory_row_with_evidence(
            "memory:mem_flat",
            "accepted",
            &["test: existing", "human:test: first"],
            Some("[{\"kind\":\"human\",\"ref\":\"test: first\",\"excerpt\":\"\"}]"),
        );
        let fake_replay = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![(
            "SELECT * FROM memory:mem_flat",
            crate::test_support::rows_of(vec![repaired]),
        )]));
        let svc_replay = crate::search::SearchService::new(
            Some(fake_replay.clone()),
            Some(crate::test_support::fake_ai()),
        );
        let replay = svc_replay
            .promote_memory(
                &crate::ActorContext::LOCAL,
                MemoryPromoteParams {
                    id: "memory:mem_flat".into(),
                    evidence: "test: first".into(),
                    actor: "alice".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("repaired replay");
        assert!(!replay.changed);
        assert_eq!(replay.evidence_count, 2);
        assert!(
            fake_replay
                .smart_calls
                .lock()
                .unwrap()
                .iter()
                .all(|query| !query.starts_with("UPDATE")),
            "a repaired replay must not issue an UPDATE"
        );
    }

    #[tokio::test]
    async fn review_memory_requires_a_trusted_local_actor() {
        let pending = memory_row_with_review("memory:mem_1", "pending");
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![(
            "SELECT * FROM memory:mem_1",
            crate::test_support::rows_of(vec![pending]),
        )]));
        let svc =
            crate::search::SearchService::new(Some(fake), Some(crate::test_support::fake_ai()));
        let err = svc
            .review_memory(
                &crate::ActorContext::remote_untrusted(),
                "memory:mem_1",
                ReviewAction::Accept,
                "",
                "",
                None,
                "alice",
            )
            .await
            .expect_err("remote untrusted review");
        assert!(err.to_string().contains("trusted local actor"), "{err}");
    }

    #[tokio::test]
    async fn promote_memory_gates_on_evidence_and_confidence() {
        use ibis_db::value::Value;
        let mut weak = ibis_db::value::Object::new();
        weak.insert("review".to_string(), Value::String("pending".to_string()));
        let mut evidence = ibis_db::value::Object::new();
        evidence.insert("review".to_string(), Value::String("pending".to_string()));
        evidence.insert(
            "evidence".to_string(),
            Value::from_t(vec![Value::String("test: auth_test".to_string())]),
        );
        let pending_weak = crate::test_support::obj(vec![
            ("id", Value::from_t("memory:weak")),
            ("kind", Value::from_t("fix")),
            ("content", Value::from_t("weak fix")),
            ("status", Value::from_t("current")),
            ("visibility", Value::from_t("team")),
            ("owner", Value::from_t("unknown")),
            ("confidence", Value::from_t(0.5f64)),
            ("details", Value::Object(weak)),
        ]);
        let pending_evidence = crate::test_support::obj(vec![
            ("id", Value::from_t("memory:evidence")),
            ("kind", Value::from_t("fix")),
            ("content", Value::from_t("evidence fix")),
            ("status", Value::from_t("current")),
            ("visibility", Value::from_t("team")),
            ("owner", Value::from_t("unknown")),
            ("confidence", Value::from_t(0.5f64)),
            ("details", Value::Object(evidence)),
        ]);
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![
            (
                "SELECT * FROM memory:weak",
                crate::test_support::rows_of(vec![pending_weak]),
            ),
            (
                "SELECT * FROM memory:evidence",
                crate::test_support::rows_of(vec![pending_evidence]),
            ),
            ("UPDATE memory:evidence", Value::None),
        ]));
        let svc =
            crate::search::SearchService::new(Some(fake), Some(crate::test_support::fake_ai()));

        let err = svc
            .promote_memory(
                &crate::ActorContext::LOCAL,
                MemoryPromoteParams {
                    id: "memory:weak".into(),
                    ..Default::default()
                },
            )
            .await
            .expect_err("weak fix cannot be promoted");
        assert!(err.to_string().contains("confidence"), "{err}");

        let promoted = svc
            .promote_memory(
                &crate::ActorContext::LOCAL,
                MemoryPromoteParams {
                    id: "memory:evidence".into(),
                    confidence: Some(0.8),
                    ..Default::default()
                },
            )
            .await
            .expect("evidence-backed promotion");
        assert!(promoted.changed);
        assert_eq!(promoted.review, "accepted");
        assert_eq!(promoted.confidence, 0.8);
        assert_eq!(promoted.evidence_count, 1);
    }

    #[tokio::test]
    async fn promote_memory_accepts_an_explicit_statement_for_decision_kinds() {
        use ibis_db::value::Value;
        let mut details = ibis_db::value::Object::new();
        details.insert("review".to_string(), Value::String("pending".to_string()));
        let pending = crate::test_support::obj(vec![
            ("id", Value::from_t("memory:decision")),
            ("kind", Value::from_t("decision")),
            ("content", Value::from_t("we chose the daemon topology")),
            ("status", Value::from_t("current")),
            ("visibility", Value::from_t("team")),
            ("owner", Value::from_t("unknown")),
            ("confidence", Value::from_t(0.9f64)),
            ("details", Value::Object(details)),
        ]);
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![
            (
                "SELECT * FROM memory:decision",
                crate::test_support::rows_of(vec![pending]),
            ),
            ("UPDATE memory:decision", Value::None),
        ]));
        let svc =
            crate::search::SearchService::new(Some(fake), Some(crate::test_support::fake_ai()));
        let promoted = svc
            .promote_memory(
                &crate::ActorContext::LOCAL,
                MemoryPromoteParams {
                    id: "memory:decision".into(),
                    reason: "owner stated the decision in the session".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("explicit statement promotes a decision");
        assert!(promoted.changed);
        assert_eq!(promoted.review, "accepted");
    }

    #[tokio::test]
    async fn load_session_context_excludes_pending_memories() {
        let rows = vec![
            memory_row_with_review("memory:pending", "pending"),
            memory_row_with_review("memory:accepted", "accepted"),
        ];
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::new(vec![(
            "FROM memory",
            crate::test_support::rows_of(rows),
        )]));
        let svc =
            crate::search::SearchService::new(Some(fake), Some(crate::test_support::fake_ai()));
        let session = svc
            .load_session_context(&crate::ActorContext::LOCAL, "repo:⟨proj⟩", "", "", "")
            .await
            .expect("session context");
        for memories in [
            &session.rules,
            &session.recent_failures,
            &session.top_memories,
            &session.decisions,
        ] {
            assert!(
                memories.iter().all(|memory| memory.id != "memory:pending"),
                "pending must never reach the session payload: {memories:?}"
            );
        }
    }

    /// WQ-9 T4.2: the search budget cuts the ranked tail whole-item and
    /// reports the cut on every kept row.
    #[tokio::test]
    async fn search_payload_budget_cuts_the_tail() {
        let mut svc = crate::search::SearchService::new(None, None);
        let mut cfg = ibis_core::config::MemoryDynamicsConfig {
            enabled: true,
            mode: "enforce".to_string(),
            ..Default::default()
        };
        cfg.payload_budget.memory_search_max_tokens = 128;
        svc.dynamics = crate::memory::dynamics::DynamicsSettings::from_config(&cfg);
        let memories: Vec<Memory> = (0..5)
            .map(|index| Memory {
                id: format!("memory:m{index}"),
                title: format!("m{index}"),
                content: "x".repeat(600),
                ..Default::default()
            })
            .collect();
        let out = svc.budget_search_payload(memories, None, false);
        assert_eq!(out.len(), 1, "the budget keeps the ranked head");
        assert!(out[0].truncated);
        assert_eq!(out[0].omitted_count, 4);
    }

    /// WQ-9 T4.2: `include_dynamics=false` strips the block and every
    /// top-level mirror; the default keeps the pre-T4.2 payload.
    #[tokio::test]
    async fn include_dynamics_false_strips_the_block() {
        let svc = crate::search::SearchService::new(None, None);
        let memory = Memory {
            id: "memory:m1".to_string(),
            kind: "decision".to_string(),
            memory_tier: "slow".to_string(),
            dynamics: Some(MemoryDynamics {
                pinned: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let stripped = svc.budget_search_payload(vec![memory.clone()], Some(false), true);
        assert!(stripped[0].dynamics.is_none());
        assert!(stripped[0].memory_tier.is_empty());
        assert!(stripped[0].pinned.is_none());
        assert!(stripped[0].relevance_weight.is_none());
        let kept = svc.budget_search_payload(vec![memory], Some(true), true);
        assert!(kept[0].dynamics.is_some());
        assert_eq!(kept[0].memory_tier, "slow");
    }

    /// WQ-9 T4.2: an unknown tier filter is rejected before any DB work.
    #[tokio::test]
    async fn search_tier_filter_is_validated() {
        let fake = std::sync::Arc::new(crate::test_support::FakeDb::default());
        let svc =
            crate::search::SearchService::new(Some(fake), Some(crate::test_support::fake_ai()));
        let err = svc
            .search_memory(
                &crate::ActorContext::LOCAL,
                MemorySearchParams {
                    project_name: "repo:⟨proj⟩".to_string(),
                    query: "billing".to_string(),
                    tiers: vec!["banana".to_string()],
                    ..Default::default()
                },
            )
            .await
            .expect_err("unknown tier");
        assert!(err.to_string().contains("tier filter"), "{err}");
    }
}
