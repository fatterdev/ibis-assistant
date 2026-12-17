//! Session identity and context assembly.
//!
//! WQ-13 B2 adds the first-class `session:<ulid>` row (D2: the session is the
//! conversation): bind-once on `(repo, harness, external_id)`, `start_commit`
//! from the first capture, an explicit `ended_at`, and the read-side
//! resolution that keeps `memory_access.session_key` on the internal id.
//!
//! Session context assembly: the single bounded payload a fresh agent session
//! loads.
//!
//! WQ-9 T4.2 replaces the two near-duplicate semantic searches (F6) with one
//! search and derives the `decisions` view from it, then applies the
//! `MemoryPayloadBudget` (`memory.dynamics.payload_budget.session_context_max_tokens`).
//! The response carries additive `session_id`, `tiers` and `budget` fields.

use std::collections::HashSet;
use std::time::Duration;

use ibis_ai::types::estimate_tokens;
use ibis_db::value::Value;

use super::{bind, repo_record_id, Bindings, Memory, Workstream};
use crate::error::{Result, SearchError};
use crate::rows;
use crate::search::SearchService;

/// A compact pointer to useful non-memory graph context.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GraphHint {
    pub kind: String,
    pub subject: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub detail: String,
    #[serde(
        rename = "record_id",
        skip_serializing_if = "String::is_empty",
        default
    )]
    pub record_id: String,
}

/// WQ-9 T4.2: how many memories of each tier the payload carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionTiers {
    pub fast: usize,
    pub medium: usize,
    pub slow: usize,
}

/// WQ-9 T4.2: the token budget outcome for the session payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionBudget {
    /// Total estimated tokens: fixed sections + kept semantic block + graph hints.
    pub tokens: usize,
    /// The semantic block was cut.
    pub truncated: bool,
    /// Semantic items dropped by the cut.
    pub omitted_count: usize,
    /// WQ-9 T4.2 residual 1: estimated tokens of the kept fixed sections.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub fixed_tokens: usize,
    /// WQ-9 T4.2 residual 1: the fixed sections were cut.
    #[serde(default, skip_serializing_if = "is_false")]
    pub fixed_truncated: bool,
    /// WQ-9 T4.2 residual 1: fixed items dropped (rules, failures, working state).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub fixed_omitted: usize,
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// WQ-14 T1.4: bounded health block carried by the session-start payload.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SessionHealth {
    /// Worst snapshot status (`ok` | `degraded` | `error`).
    pub status: String,
    /// Number of snapshot warnings behind the status.
    #[serde(default)]
    pub warnings: usize,
    /// At most [`SESSION_HEALTH_MAX_ADVICE`] `warn`/`error` advice rows.
    pub advice: Vec<SessionHealthAdvice>,
}

/// One bounded advice row in the session-start health block.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SessionHealthAdvice {
    pub rule: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

/// WQ-14 T1.4: session-start health block bounds.
pub const SESSION_HEALTH_MAX_ADVICE: usize = 3;
/// WQ-14 T1.4: hard token bound for the serialized health block.
pub const SESSION_HEALTH_MAX_TOKENS: usize = 200;
/// WQ-14 T1.4: session-start health reads are bounded; a slow/down DB must
/// never delay the session payload.
const SESSION_HEALTH_READ_TIMEOUT: Duration = Duration::from_millis(250);
const SESSION_HEALTH_MESSAGE_CHARS: usize = 140;
const SESSION_HEALTH_ACTION_CHARS: usize = 80;

/// The bounded payload a fresh agent session loads.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SessionContext {
    pub working_state: Option<Memory>,
    pub rules: Vec<Memory>,
    pub recent_failures: Vec<Memory>,
    pub top_memories: Vec<Memory>,
    pub decisions: Vec<Memory>,
    pub workstreams: Vec<Workstream>,
    pub graph_hints: Vec<GraphHint>,
    /// WQ-14 T1.4: optional bounded product-health block (fail-open).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<SessionHealth>,
    /// WQ-9 T4.2: the caller's session identity (also the access-log key).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    /// WQ-9 T4.2: tier counts across the payload (enforce only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiers: Option<SessionTiers>,
    /// WQ-9 T4.2: budget outcome (enforce only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<SessionBudget>,
}

fn memory_tokens(memory: &Memory) -> usize {
    crate::memory::payload::estimate_memory_tokens(memory)
}

// ─────────────────────────────────────────────────────────────────────────
// WQ-13 B2 — first-class session identity (`session:<ulid>`, bind-once)
// ─────────────────────────────────────────────────────────────────────────

/// External session ids are opaque harness strings; the row keeps a bounded
/// copy, the internal record id is minted independently.
pub const MAX_EXTERNAL_SESSION_ID_CHARS: usize = 128;
/// Session actor bound.
pub const MAX_SESSION_ACTOR_CHARS: usize = 128;
/// Session branch bound.
pub const MAX_SESSION_BRANCH_CHARS: usize = 128;
/// Git commit bound (40-char SHA-1 or 64-char SHA-256 OIDs fit).
pub const MAX_SESSION_COMMIT_CHARS: usize = 64;

/// One resolved session binding. `created=true` only for the capture that
/// minted the row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionBinding {
    pub id: String,
    pub external_id: String,
    pub harness: String,
    pub branch: String,
    pub start_commit: String,
    pub created: bool,
}

/// Bounds an external session id. Empty input means "no session".
fn normalize_external_id(raw: &str) -> String {
    raw.trim()
        .chars()
        .take(MAX_EXTERNAL_SESSION_ID_CHARS)
        .collect()
}

/// Bounds a session branch (slashes, dots and dashes are legitimate).
pub(crate) fn normalize_branch(raw: &str) -> String {
    raw.trim().chars().take(MAX_SESSION_BRANCH_CHARS).collect()
}

/// Bounds the session actor.
fn normalize_actor(raw: &str) -> String {
    raw.trim().chars().take(MAX_SESSION_ACTOR_CHARS).collect()
}

/// One id form for every string reference (`provenance.session`,
/// `memory_access.session_key`, the read echo): the canonical wrapped
/// `session:<ulid>` rendering, never the decoded plain form.
fn canonical_session_id(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    ibis_db::ids::format_record_id(ibis_db::schema::names::SESSION, raw)
}

fn session_from_row(row: &ibis_db::value::Object) -> SessionBinding {
    SessionBinding {
        id: canonical_session_id(&rows::record_id(rows::field(row, "id"))),
        external_id: rows::scalar_string(rows::field(row, "external_id")),
        harness: rows::scalar_string(rows::field(row, "harness")),
        branch: rows::scalar_string(rows::field(row, "branch")),
        start_commit: rows::scalar_string(rows::field(row, "start_commit")),
        created: false,
    }
}

/// Accepts a git object id only: bounded, hex. A branch/tag name in the
/// commit slot is dropped instead of being stored as a false commit.
pub(crate) fn normalize_commit(raw: &str) -> String {
    let value = raw.trim();
    if value.is_empty()
        || value.chars().count() > MAX_SESSION_COMMIT_CHARS
        || !value.chars().all(|c| c.is_ascii_hexdigit())
    {
        return String::new();
    }
    value.to_ascii_lowercase()
}

impl SearchService {
    /// Resolves the `session:<ulid>` row for `(repo, harness, external id)`,
    /// creating it on the first capture (D2: the session is the conversation).
    ///
    /// Bind-once: an existing row wins, whatever branch/commit the later
    /// capture carries; `start_commit` is the first capture's commit and is
    /// never rewritten. Two *known* harnesses reusing one external id get two
    /// rows; the `unknown` placeholder (capture paths that cannot send a
    /// harness) adopts an unambiguous existing row and is upgraded by the
    /// first known harness. `None` when the caller has no external session id.
    pub async fn resolve_or_create_session(
        &self,
        project_name: &str,
        external_id: &str,
        harness: &str,
        actor: &str,
        branch: &str,
        start_commit: &str,
    ) -> Result<Option<SessionBinding>> {
        let external_id = normalize_external_id(external_id);
        if external_id.is_empty() {
            return Ok(None);
        }
        // `load_session_context` echoes the internal id; an agent that passes
        // it back must resolve to the same row, never mint a second one with
        // the internal id as an external key.
        if ibis_db::ids::is_session_id(&external_id) {
            return match self.find_session_by_id(&external_id).await? {
                Some(binding) => Ok(Some(binding)),
                None => Err(SearchError::other(format!(
                    "session {external_id} does not exist; pass the harness external id or omit session_id"
                ))),
            };
        }
        let harness = super::capture::normalize_harness(harness);
        // WQ-13 B6: a session binds to an assigned repo, never a display name.
        let Some(repo_id) = repo_record_id(project_name)? else {
            return Err(SearchError::other("session requires a project"));
        };
        if let Some(existing) = self.find_session(&repo_id, &external_id, &harness).await? {
            return Ok(Some(existing));
        }
        // The harness is a missing input on `capture_observation` (the CLI
        // text path cannot send it yet), so `unknown` is a placeholder, not a
        // second harness. When exactly one row carries the external id and
        // either side is the placeholder, adopt that row instead of splitting
        // the conversation; a known harness upgrades the placeholder once.
        // Two *known* harnesses still get two rows (the handoff's risk rule).
        let candidates = self
            .find_sessions_for_external(&repo_id, &external_id)
            .await?;
        if let [existing] = candidates.as_slice() {
            if harness == "unknown" || existing.harness == "unknown" {
                let mut adopted = existing.clone();
                if adopted.harness == "unknown" && harness != "unknown" {
                    // Upgrade the placeholder once; the WHERE keeps a
                    // concurrent known harness from being overwritten.
                    let sql = format!(
                        "UPDATE {} SET harness = $harness WHERE harness = 'unknown' RETURN AFTER;",
                        adopted.id
                    );
                    let bindings: Bindings =
                        vec![("harness".into(), Value::from_t(harness.as_str()))];
                    match self.require_db()?.smart_query(&sql, bind(bindings)).await {
                        Ok(outcome) => {
                            let rows = rows::normalize_rows(&outcome).unwrap_or_default();
                            if let Some(row) = rows::object_rows(&rows).into_iter().next() {
                                adopted.harness = rows::scalar_string(rows::field(row, "harness"));
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                "session {}: harness upgrade to {harness:?} failed: {err}",
                                adopted.id
                            );
                        }
                    }
                }
                return Ok(Some(adopted));
            }
        }

        let id = ibis_db::ids::new_session_id();
        let actor = normalize_actor(actor);
        let branch = normalize_branch(branch);
        let start_commit = normalize_commit(start_commit);
        let mut bindings: Bindings = vec![
            ("external".into(), Value::from_t(external_id.as_str())),
            ("harness".into(), Value::from_t(harness.as_str())),
        ];
        let mut sets = vec![
            format!("repo = {repo_id}"),
            "external_id = $external".to_string(),
            "harness = $harness".to_string(),
            "started_at = time::now()".to_string(),
        ];
        if !actor.is_empty() {
            bindings.push(("actor".into(), Value::from_t(actor.as_str())));
            sets.push("actor = $actor".to_string());
        }
        if !branch.is_empty() {
            bindings.push(("branch".into(), Value::from_t(branch.as_str())));
            sets.push("branch = $branch".to_string());
        }
        if !start_commit.is_empty() {
            bindings.push(("start_commit".into(), Value::from_t(start_commit.as_str())));
            sets.push("start_commit = $start_commit".to_string());
        }
        let sql = format!("CREATE {id} SET {};", sets.join(", "));
        match self.require_db()?.smart_query(&sql, bind(bindings)).await {
            Ok(_) => Ok(Some(SessionBinding {
                id,
                external_id,
                harness,
                branch,
                start_commit,
                created: true,
            })),
            Err(err) => {
                // A concurrent first capture may have won the UNIQUE binding;
                // the row is the answer in that case, not the error.
                if let Some(existing) = self.find_session(&repo_id, &external_id, &harness).await? {
                    return Ok(Some(existing));
                }
                Err(SearchError::other(format!("create session: {err}")))
            }
        }
    }

    /// Read-only resolution for `load_session_context` (never creates).
    ///
    /// The write key includes `harness`, but the read surface has no harness:
    /// an external id resolves only when exactly one row carries it. Two
    /// harnesses reusing one external id stay distinguishable and the caller
    /// keeps its external key instead of guessing a row.
    pub async fn resolve_session_id(
        &self,
        project_name: &str,
        external_id: &str,
    ) -> Result<Option<String>> {
        let external_id = normalize_external_id(external_id);
        if external_id.is_empty() {
            return Ok(None);
        }
        if ibis_db::ids::is_session_id(&external_id) {
            return Ok(Some(canonical_session_id(&external_id)));
        }
        let Some(repo_id) = repo_record_id(project_name)? else {
            return Err(SearchError::other("session requires a project"));
        };
        let sql = format!(
            "SELECT id FROM session WHERE repo = {repo_id} AND external_id = $external LIMIT 2;"
        );
        let bindings: Bindings = vec![("external".into(), Value::from_t(external_id.as_str()))];
        let outcome = self
            .require_db()?
            .smart_query(&sql, bind(bindings))
            .await
            .map_err(|e| SearchError::other(format!("resolve session: {e}")))?;
        let rows = rows::normalize_rows(&outcome).unwrap_or_default();
        let ids: Vec<String> = rows::object_rows(&rows)
            .into_iter()
            .map(|row| rows::record_id(rows::field(row, "id")))
            .filter(|id| ibis_db::ids::is_session_id(id))
            .map(|id| canonical_session_id(&id))
            .collect();
        Ok((ids.len() == 1).then(|| ids[0].clone()))
    }

    /// Explicit session close: sets `ended_at` once. Idempotent (an already
    /// closed row matches nothing). Returns `true` when a row was closed.
    pub async fn close_session(
        &self,
        project_name: &str,
        external_id: &str,
        harness: &str,
    ) -> Result<bool> {
        let external_id = normalize_external_id(external_id);
        if external_id.is_empty() {
            return Ok(false);
        }
        let harness = super::capture::normalize_harness(harness);
        let Some(repo_id) = repo_record_id(project_name)? else {
            return Err(SearchError::other("session requires a project"));
        };
        let sql = format!(
            "UPDATE session SET ended_at = time::now() \
             WHERE repo = {repo_id} AND harness = $harness AND external_id = $external \
             AND ended_at = NONE RETURN AFTER;"
        );
        let bindings: Bindings = vec![
            ("harness".into(), Value::from_t(harness.as_str())),
            ("external".into(), Value::from_t(external_id.as_str())),
        ];
        let outcome = self
            .require_db()?
            .smart_query(&sql, bind(bindings))
            .await
            .map_err(|e| SearchError::other(format!("close session: {e}")))?;
        let rows = rows::normalize_rows(&outcome).unwrap_or_default();
        Ok(!rows::object_rows(&rows).is_empty())
    }

    /// Resolves an already-internal `session:<ulid>` (the `load_session_context`
    /// echo) without creating anything.
    async fn find_session_by_id(&self, id: &str) -> Result<Option<SessionBinding>> {
        let id = canonical_session_id(id);
        if !ibis_db::ids::is_session_id(&id) {
            return Ok(None);
        }
        let sql = format!(
            "SELECT id, external_id, harness, branch, start_commit FROM session \
             WHERE id = {id} LIMIT 1;"
        );
        let outcome = self
            .require_db()?
            .smart_query(&sql, bind(Bindings::new()))
            .await
            .map_err(|e| SearchError::other(format!("find session by id: {e}")))?;
        let rows = rows::normalize_rows(&outcome).unwrap_or_default();
        let Some(row) = rows::object_rows(&rows).into_iter().next() else {
            return Ok(None);
        };
        Ok(Some(session_from_row(row)))
    }

    /// Up to two rows carrying one external id (the ambiguity probe).
    async fn find_sessions_for_external(
        &self,
        repo_id: &str,
        external_id: &str,
    ) -> Result<Vec<SessionBinding>> {
        let sql = format!(
            "SELECT id, external_id, harness, branch, start_commit FROM session \
             WHERE repo = {repo_id} AND external_id = $external LIMIT 2;"
        );
        let bindings: Bindings = vec![("external".into(), Value::from_t(external_id))];
        let outcome = self
            .require_db()?
            .smart_query(&sql, bind(bindings))
            .await
            .map_err(|e| SearchError::other(format!("find session candidates: {e}")))?;
        let rows = rows::normalize_rows(&outcome).unwrap_or_default();
        Ok(rows::object_rows(&rows)
            .into_iter()
            .map(session_from_row)
            .collect())
    }

    async fn find_session(
        &self,
        repo_id: &str,
        external_id: &str,
        harness: &str,
    ) -> Result<Option<SessionBinding>> {
        let sql = format!(
            "SELECT id, external_id, harness, branch, start_commit FROM session \
             WHERE repo = {repo_id} AND harness = $harness AND external_id = $external LIMIT 1;"
        );
        let bindings: Bindings = vec![
            ("harness".into(), Value::from_t(harness)),
            ("external".into(), Value::from_t(external_id)),
        ];
        let outcome = self
            .require_db()?
            .smart_query(&sql, bind(bindings))
            .await
            .map_err(|e| SearchError::other(format!("find session: {e}")))?;
        let rows = rows::normalize_rows(&outcome).unwrap_or_default();
        let Some(row) = rows::object_rows(&rows).into_iter().next() else {
            return Ok(None);
        };
        Ok(Some(session_from_row(row)))
    }
}

impl SearchService {
    /// `LoadSessionContext: combines personal working state, team rules,
    /// recent memory/log failures, semantic memories, and active graph
    /// workstreams.
    pub async fn load_session_context(
        &self,
        actor_ctx: &crate::ActorContext,
        project_name: &str,
        branch: &str,
        actor: &str,
        session_id: &str,
    ) -> Result<SessionContext> {
        // WQ-13 B2: the read path never creates a session. A unique external
        // id resolves to the internal `session:<ulid>`; an ambiguous one (two
        // harnesses reusing it) keeps the caller's key. Resolution is
        // fail-open: a store hiccup must not blank the session start.
        let external_session = session_id.trim().to_string();
        let resolved_session = if external_session.is_empty() {
            None
        } else {
            match self
                .resolve_session_id(project_name, &external_session)
                .await
            {
                Ok(id) => id,
                Err(err) => {
                    tracing::warn!("load_session_context: session resolution unavailable: {err}");
                    None
                }
            }
        };
        let access_key = resolved_session
            .clone()
            .unwrap_or_else(|| external_session.clone());
        let mut session = SessionContext {
            session_id: resolved_session.unwrap_or(external_session),
            working_state: self
                .get_working_state(actor_ctx, project_name, branch, actor)
                .await
                .map_err(|e| SearchError::wrap("load working state", e))?,
            rules: self
                .get_rules(project_name, "", &[], 20)
                .await
                .map_err(|e| SearchError::wrap("load rules", e))?,
            recent_failures: self
                .recent_failures(&super::queries::RecentFailuresParams {
                    project_name: project_name.to_string(),
                    limit: 5,
                    ..Default::default()
                })
                .await
                .map_err(|e| SearchError::wrap("load recent failures", e))?,
            ..Default::default()
        };

        // WQ-12 T1.3: the session-start payload is durable truth only. The
        // queries already filter at the source; this guard keeps the
        // contract even if a future read path forgets the predicate.
        session
            .rules
            .retain(|memory| !super::details::review_is_pending(&memory.details));
        session
            .recent_failures
            .retain(|memory| !super::details::review_is_pending(&memory.details));

        // One semantic search (F6: the old code ran two near-identical ones).
        // The decisions view is derived from the same ranked list. A provider
        // outage must not blank the session start: rules/failures/working state
        // still load.
        let top = match self
            .search_memory(
                actor_ctx,
                super::MemorySearchParams {
                    project_name: project_name.to_string(),
                    query: "current project decisions, constraints, designs, fixes, gotchas, and important facts"
                        .to_string(),
                    kinds: ["decision", "constraint", "design", "fix", "gotcha", "fact"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    status: "current".to_string(),
                    limit: 10,
                    actor: actor.to_string(),
                    session_key: access_key.clone(),
                    skip_budget: true,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(memories) => memories,
            Err(err) => {
                tracing::warn!("load_session_context: top memories unavailable: {err}");
                Vec::new()
            }
        };

        // WQ-9 T4.2 residual 1: the fixed sections have their own cap in
        // enforce mode (rules > failures > working state, whole items only).
        // Off/shadow keep the pre-T4.2 shape: no trimming, no budget block.
        let fixed = if self.dynamics.is_enforce() {
            let budgeted = crate::memory::payload::apply_fixed_section_budget(
                session.working_state.take(),
                std::mem::take(&mut session.rules),
                std::mem::take(&mut session.recent_failures),
                self.dynamics.payload_budget.fixed_sections_max_tokens,
            );
            let outcome = (budgeted.tokens, budgeted.truncated, budgeted.omitted_count);
            session.working_state = budgeted.working_state;
            session.rules = budgeted.rules;
            session.recent_failures = budgeted.recent_failures;
            Some(outcome)
        } else {
            None
        };

        // The semantic block keeps the full `session_context_max_tokens`
        // budget; the fixed cap is additive, so the worst case is
        // `session_context_max_tokens + fixed_sections_max_tokens` (plus the
        // graph hints and one oversized semantic hit).
        let budgeted = if self.dynamics.is_enforce() {
            crate::memory::payload::apply_memory_budget(
                top,
                self.dynamics.payload_budget.session_context_max_tokens,
            )
        } else {
            crate::memory::payload::BudgetedMemories {
                memories: top,
                tokens: 0,
                truncated: false,
                omitted_count: 0,
            }
        };
        session.top_memories = budgeted.memories;
        session
            .top_memories
            .retain(|memory| !super::details::review_is_pending(&memory.details));
        session.decisions = session
            .top_memories
            .iter()
            .filter(|memory| {
                matches!(
                    memory.kind.trim().to_lowercase().as_str(),
                    "decision" | "constraint" | "design"
                )
            })
            .cloned()
            .collect();

        session.workstreams = self.active_workstreams(project_name, 5).await?;
        session.graph_hints = session_graph_hints(&session.recent_failures, &session.workstreams);

        let mut seen: HashSet<String> = HashSet::new();
        let mut tiers = SessionTiers::default();
        let mut tokens = 0usize;
        let mut count = |memory: &Memory, tiers: &mut SessionTiers, tokens: &mut usize| {
            if !seen.insert(memory.id.clone()) {
                return;
            }
            *tokens = tokens.saturating_add(memory_tokens(memory));
            match memory.memory_tier.trim().to_lowercase().as_str() {
                "fast" => tiers.fast += 1,
                "slow" => tiers.slow += 1,
                _ => tiers.medium += 1,
            }
        };
        if let Some(memory) = &session.working_state {
            count(memory, &mut tiers, &mut tokens);
        }
        for memory in session
            .rules
            .iter()
            .chain(session.recent_failures.iter())
            .chain(session.top_memories.iter())
        {
            count(memory, &mut tiers, &mut tokens);
        }
        for hint in &session.graph_hints {
            tokens = tokens
                .saturating_add(estimate_tokens(&hint.subject))
                .saturating_add(estimate_tokens(&hint.detail));
        }
        // The tier/budget block is enforce-only, so off/shadow session
        // payloads keep their pre-T4.2 shape (only the additive `session_id`
        // is echoed).
        if self.dynamics.is_enforce() {
            let (fixed_tokens, fixed_truncated, fixed_omitted) =
                fixed.expect("enforce session context always caps fixed sections");
            session.tiers = Some(tiers);
            session.budget = Some(SessionBudget {
                tokens,
                truncated: budgeted.truncated,
                omitted_count: budgeted.omitted_count,
                fixed_tokens,
                fixed_truncated,
                fixed_omitted,
            });
        }
        // WQ-14 T1.4: optional bounded product-health block. Fail-open by
        // construction: every error inside `session_health` becomes `None`.
        session.health = self.session_health(project_name).await;
        Ok(session)
    }

    /// WQ-14 T1.4: the session-start health block. Reads the latest persisted
    /// snapshot and at most [`SESSION_HEALTH_MAX_ADVICE`] `warn`/`error`
    /// advice rows; any error, missing snapshot or disabled collector yields
    /// `None` (the session payload is never failed by health).
    async fn session_health(&self, project_name: &str) -> Option<SessionHealth> {
        if !self.health_enabled || !self.health_session_start {
            return None;
        }
        let db = self.db.as_ref()?;
        let project = project_name.trim();
        let project_arg = (!project.is_empty()).then_some(project);
        let snapshot = match tokio::time::timeout(
            SESSION_HEALTH_READ_TIMEOUT,
            crate::health::latest_snapshot(db.as_ref(), project_arg),
        )
        .await
        {
            Ok(Ok(Some(snapshot))) => snapshot,
            _ => return None,
        };
        if snapshot.status == ibis_core::health::HealthStatus::Disabled {
            return None;
        }
        let advice = match tokio::time::timeout(
            SESSION_HEALTH_READ_TIMEOUT,
            crate::health::advice(
                db.as_ref(),
                project_arg,
                true,
                false,
                SESSION_HEALTH_MAX_ADVICE,
            ),
        )
        .await
        {
            Ok(Ok(advice)) => advice,
            _ => Vec::new(),
        };
        let status = if advice
            .iter()
            .any(|item| item.severity == ibis_core::health::Severity::Error)
        {
            ibis_core::health::HealthStatus::Error
        } else if advice
            .iter()
            .any(|item| item.severity == ibis_core::health::Severity::Warn)
        {
            ibis_core::health::HealthStatus::Degraded
        } else {
            snapshot.status
        };
        let mut block = SessionHealth {
            status: status.as_str().to_string(),
            warnings: snapshot.warnings.len(),
            advice: advice
                .into_iter()
                .take(SESSION_HEALTH_MAX_ADVICE)
                .map(session_health_advice)
                .collect(),
        };
        if block.advice.is_empty() && block.status == "ok" {
            return None;
        }
        while block.advice.len() > SESSION_HEALTH_MAX_ADVICE {
            block.advice.pop();
        }
        let mut serialized = serde_json::to_string(&block).unwrap_or_default();
        if estimate_tokens(&serialized) > SESSION_HEALTH_MAX_TOKENS {
            for item in &mut block.advice {
                item.message = truncate_chars(&item.message, 80);
            }
            serialized = serde_json::to_string(&block).unwrap_or_default();
        }
        while estimate_tokens(&serialized) > SESSION_HEALTH_MAX_TOKENS && !block.advice.is_empty() {
            block.advice.pop();
            serialized = serde_json::to_string(&block).unwrap_or_default();
        }
        // A status-only block cannot exceed the bound; keep it even when the
        // advice list was cut entirely.
        Some(block)
    }

    /// `activeWorkstreams (project literal is a sanitized identifier).
    ///
    /// WQ-13 B4: a workstream is repo-scoped through its member memories
    /// (`part_of_workstream.in` = memory), so the repo's scope union selects
    /// its workstreams. The old `workstream.project` predicate referenced a
    /// field the SCHEMAFULL table never declared (no writer), so it matched
    /// nothing; the union through the graph is the honest translation.
    async fn active_workstreams(
        &self,
        project_name: &str,
        limit: usize,
    ) -> Result<Vec<Workstream>> {
        let db = self.require_db()?;
        let mut where_parts = vec!["status = 'active'".to_string()];
        let project = project_name.trim();
        // WQ-13 B6: a display name is not an identity; it selects no
        // workstreams.
        let repo_id = match repo_record_id(project) {
            Ok(id) => id,
            Err(_) => return Ok(Vec::new()),
        };
        if let Some(repo_id) = repo_id {
            where_parts.push(format!(
                "id IN (SELECT VALUE out FROM part_of_workstream WHERE in IN \
                 (SELECT VALUE id FROM memory WHERE {}))",
                super::memory_scope_union_sql("", &repo_id, false)
            ));
        }
        let sql = format!(
            "SELECT id, name, status FROM workstream WHERE {} ORDER BY created_at DESC LIMIT {limit};",
            where_parts.join(" AND ")
        );
        let outcome = db
            .execute(&sql)
            .await
            .map_err(|e| SearchError::other(format!("load active workstreams: {e}")))?;
        let Some(rows_values) = rows::normalize_rows(&outcome) else {
            return Ok(Vec::new());
        };
        let mut workstreams = Vec::new();
        for row in rows::object_rows(&rows_values) {
            workstreams.push(Workstream {
                id: rows::record_id(rows::field(row, "id")),
                name: rows::scalar_string(rows::field(row, "name")),
                status: rows::scalar_string(rows::field(row, "status")),
            });
        }
        Ok(workstreams)
    }
}

/// WQ-14 T1.4: projects one persisted advice row onto the bounded session
/// block shape (rule id, truncated message, concrete action).
fn session_health_advice(advice: ibis_core::health::HealthAdvice) -> SessionHealthAdvice {
    SessionHealthAdvice {
        rule: advice.rule.as_str().to_string(),
        message: truncate_chars(&advice.message, SESSION_HEALTH_MESSAGE_CHARS),
        action: advice
            .action
            .as_ref()
            .map(session_health_action)
            .filter(|action| !action.is_empty()),
    }
}

fn session_health_action(action: &ibis_core::health::HealthAction) -> String {
    let mut rendered = action
        .tool
        .clone()
        .or_else(|| action.command.clone())
        .unwrap_or_else(|| action.kind.as_str().to_string());
    if !action.args.is_empty() {
        rendered.push('(');
        rendered.push_str(
            &action
                .args
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        rendered.push(')');
    }
    truncate_chars(&rendered, SESSION_HEALTH_ACTION_CHARS)
}

fn truncate_chars(value: &str, max: usize) -> String {
    let value = value.trim();
    if value.chars().count() <= max {
        return value.to_string();
    }
    let mut out: String = value.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// `sessionGraphHints.
pub(crate) fn session_graph_hints(
    failures: &[Memory],
    workstreams: &[Workstream],
) -> Vec<GraphHint> {
    let mut hints = Vec::with_capacity(failures.len() + workstreams.len());
    for failure in failures {
        if !failure.id.starts_with("error_type:") {
            continue;
        }
        hints.push(GraphHint {
            kind: "recent_error".to_string(),
            subject: failure.title.clone(),
            detail: failure.content.clone(),
            record_id: failure.id.clone(),
        });
    }
    for workstream in workstreams {
        hints.push(GraphHint {
            kind: "active_workstream".to_string(),
            subject: workstream.name.clone(),
            detail: String::new(),
            record_id: workstream.id.clone(),
        });
    }
    hints
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::test_support::{obj, rows_of, FakeAI, FakeDb};
    use async_trait::async_trait;
    use ibis_ai::{AIProvider, AiError};
    use ibis_core::config::MemoryDynamicsConfig;
    use ibis_db::value::Value;

    struct NoEmbedding;

    #[async_trait]
    impl AIProvider for NoEmbedding {
        fn name(&self) -> &str {
            "no-embedding"
        }

        async fn is_functional(&self) -> bool {
            false
        }

        async fn embed_text(&self, _text: &str) -> std::result::Result<Vec<f32>, AiError> {
            Err(AiError::NotConfigured {
                provider: "no-embedding".to_string(),
            })
        }
    }

    /// T1.4 closure: an embedding outage blanks only the semantic lanes; the
    /// SQL-backed rules/failures still reach the session payload.
    #[tokio::test]
    async fn load_session_context_fails_open_when_embeddings_are_unavailable() {
        let fake = std::sync::Arc::new(FakeDb::new(vec![(
            "FROM memory",
            rows_of(vec![obj(vec![
                ("id", Value::from_t("memory:rule")),
                ("kind", Value::from_t("rule")),
                ("title", Value::from_t("Use pnpm")),
                ("content", Value::from_t("Never npm in this repo.")),
                ("status", Value::from_t("current")),
                ("visibility", Value::from_t("team")),
            ])]),
        )]));
        let svc = SearchService::new(Some(fake), Some(std::sync::Arc::new(NoEmbedding)));
        let session = svc
            .load_session_context(&crate::ActorContext::LOCAL, "repo:⟨proj⟩", "", "", "")
            .await
            .expect("embedding outage must not fail the whole context");
        assert_eq!(session.rules.len(), 1, "the SQL-backed rule survives");
        assert!(session.top_memories.is_empty());
        assert!(session.decisions.is_empty());
    }

    fn memory_row(
        id: &str,
        kind: &str,
        body_len: usize,
        pinned: bool,
        visibility: &str,
        owner: &str,
        created_at: &str,
    ) -> Value {
        obj(vec![
            ("id", Value::from_t(id)),
            ("kind", Value::from_t(kind)),
            ("title", Value::from_t(format!("{kind} {id}"))),
            ("content", Value::from_t("x".repeat(body_len))),
            ("status", Value::from_t("current")),
            ("visibility", Value::from_t(visibility)),
            ("owner", Value::from_t(owner)),
            ("pinned", Value::Bool(pinned)),
            ("created_at", Value::from_t(created_at)),
            ("updated_at", Value::from_t(created_at)),
        ])
    }

    fn search_row(id: &str) -> Value {
        obj(vec![
            ("id", Value::from_t(id)),
            ("kind", Value::from_t("decision")),
            (
                "title",
                Value::from_t(format!("decision {id} {}", "y".repeat(3_000))),
            ),
            ("content", Value::from_t("x".repeat(1_200))),
            ("status", Value::from_t("current")),
            ("visibility", Value::from_t("team")),
            ("score", Value::from_t(0.9f64)),
        ])
    }

    /// 10k+ fixed tokens (20 rules, 5 failures, one working state) plus 10
    /// long semantic hits, so the fixed and semantic caps both apply.
    fn session_service(mode: &str) -> SearchService {
        let mut rule_rows = Vec::new();
        for index in 0..20 {
            rule_rows.push(memory_row(
                &format!("memory:rule{index}"),
                "rule",
                1_200,
                index == 0 || index == 19,
                "team",
                "",
                &format!("2026-11-24T10:{index:02}:00Z"),
            ));
        }
        let failure_rows: Vec<Value> = (0..5)
            .map(|index| {
                memory_row(
                    &format!("memory:failure{index}"),
                    "gotcha",
                    1_200,
                    false,
                    "team",
                    "",
                    &format!("2026-11-24T09:{index:02}:00Z"),
                )
            })
            .collect();
        let working = memory_row(
            "memory:ws",
            "working_state",
            1_200,
            false,
            "personal",
            "alice",
            "2026-11-24T11:00:00Z",
        );
        let scope_ids: Vec<Value> = (0..10)
            .map(|index| Value::from_t(format!("memory:d{index}")))
            .collect();
        let search_rows: Vec<Value> = (0..10)
            .map(|index| search_row(&format!("memory:d{index}")))
            .collect();
        let fake = std::sync::Arc::new(FakeDb::new(vec![
            ("kind = 'working_state'", rows_of(vec![working])),
            ("kind IN ['rule']", rows_of(rule_rows)),
            ("kind IN $kinds", rows_of(failure_rows)),
            ("SELECT VALUE id FROM memory", rows_of(scope_ids)),
            ("vector::similarity::cosine", rows_of(search_rows)),
            ("FROM workstream", rows_of(vec![])),
        ]));
        let mut service = SearchService::new(Some(fake), Some(FakeAI::new()));
        service.dynamics =
            crate::memory::dynamics::DynamicsSettings::from_config(&MemoryDynamicsConfig {
                enabled: true,
                mode: mode.to_string(),
                ..Default::default()
            });
        service
    }

    #[tokio::test]
    async fn enforce_caps_fixed_sections_and_keeps_the_semantic_budget_additive() {
        let service = session_service("enforce");
        let session = service
            .load_session_context(
                &crate::ActorContext::LOCAL,
                "repo:⟨proj⟩",
                "",
                "alice",
                "s1",
            )
            .await
            .expect("enforce session context");
        let budget = session.budget.expect("enforce budget block");

        assert!(
            budget.fixed_tokens <= 1_500,
            "fixed block is {} tokens",
            budget.fixed_tokens
        );
        assert!(budget.fixed_truncated);
        assert_eq!(budget.fixed_omitted, 23);
        assert!(
            budget.tokens <= 5_500,
            "total payload is {} tokens",
            budget.tokens
        );
        assert!(budget.truncated, "the 4000-token semantic budget cuts");
        assert_eq!(budget.omitted_count, 7);

        assert_eq!(session.rules.len(), 2);
        assert!(
            session.rules.iter().any(|rule| rule.id == "memory:rule0"),
            "the head pinned rule survives"
        );
        assert!(
            session.rules.iter().any(|rule| rule.id == "memory:rule19"),
            "a pinned rule in the tail survives"
        );
        assert_eq!(session.recent_failures.len(), 1);
        assert!(
            session.working_state.is_none(),
            "working state is dropped whole, never truncated"
        );
        assert_eq!(session.top_memories.len(), 3);
        assert_eq!(session.decisions.len(), 3);
        assert_eq!(session.tiers.expect("enforce tiers").medium, 6);
    }

    #[tokio::test]
    async fn off_and_shadow_keep_the_pre_t42_fixed_sections() {
        for mode in ["off", "shadow"] {
            let service = session_service(mode);
            let session = service
                .load_session_context(
                    &crate::ActorContext::LOCAL,
                    "repo:⟨proj⟩",
                    "",
                    "alice",
                    "s1",
                )
                .await
                .expect("session context");
            assert!(session.budget.is_none(), "{mode} has no budget block");
            assert!(session.tiers.is_none(), "{mode} has no tier block");
            assert_eq!(session.rules.len(), 20, "{mode} keeps every rule");
            assert_eq!(
                session.recent_failures.len(),
                5,
                "{mode} keeps every failure"
            );
            assert!(
                session.working_state.is_some(),
                "{mode} keeps the working state"
            );
            assert_eq!(
                session.top_memories.len(),
                10,
                "{mode} keeps the unbudgeted semantic block"
            );
            assert_eq!(session.decisions.len(), 10, "{mode}");
        }
    }

    #[test]
    fn old_budget_json_without_fixed_fields_decodes() {
        let budget: SessionBudget =
            serde_json::from_str(r#"{"tokens":4000,"truncated":true,"omitted_count":2}"#)
                .expect("legacy session budget");
        assert_eq!(budget.tokens, 4000);
        assert!(budget.truncated);
        assert_eq!(budget.omitted_count, 2);
        assert_eq!(budget.fixed_tokens, 0);
        assert!(!budget.fixed_truncated);
        assert_eq!(budget.fixed_omitted, 0);
    }

    #[test]
    fn fixed_budget_fields_are_additive_and_skipped_when_empty() {
        let json = serde_json::to_string(&SessionBudget {
            tokens: 4000,
            truncated: false,
            omitted_count: 0,
            fixed_tokens: 0,
            fixed_truncated: false,
            fixed_omitted: 0,
        })
        .expect("serialize empty budget");
        assert_eq!(
            json,
            r#"{"tokens":4000,"truncated":false,"omitted_count":0}"#
        );

        let json = serde_json::to_string(&SessionBudget {
            tokens: 5500,
            truncated: true,
            omitted_count: 3,
            fixed_tokens: 1500,
            fixed_truncated: true,
            fixed_omitted: 5,
        })
        .expect("serialize capped budget");
        assert!(json.contains(r#""fixed_tokens":1500"#));
        assert!(json.contains(r#""fixed_truncated":true"#));
        assert!(json.contains(r#""fixed_omitted":5"#));
    }

    // ── WQ-13 B2: first-class session identity ──────────────────────────

    #[test]
    fn commit_normalization_accepts_oids_and_rejects_refs() {
        assert_eq!(normalize_commit("abc123"), "abc123");
        assert_eq!(normalize_commit("  ABC123 "), "abc123");
        assert_eq!(normalize_commit("main"), "", "a branch is not a commit");
        assert_eq!(normalize_commit(""), "");
        assert_eq!(normalize_commit(&"a".repeat(65)), "");
        assert_eq!(normalize_commit("abc\n123"), "");
    }

    #[tokio::test]
    async fn resolve_or_create_session_mints_one_ulid_and_creates_the_row() {
        let fake = Arc::new(FakeDb::default());
        let service = SearchService::new(Some(fake.clone()), Some(FakeAI::new()));
        let binding = service
            .resolve_or_create_session(
                "repo:⟨proj⟩",
                "sess-1",
                "synthetic",
                "alice",
                "main",
                "abc123",
            )
            .await
            .expect("bind")
            .expect("session");
        assert!(binding.created);
        assert!(ibis_db::ids::is_session_id(&binding.id), "{}", binding.id);
        assert_eq!(binding.external_id, "sess-1");
        assert_eq!(binding.harness, "synthetic");
        assert_eq!(binding.branch, "main");
        assert_eq!(binding.start_commit, "abc123");
        let calls = fake.smart_calls.lock().unwrap().clone();
        assert!(
            calls.iter().any(|sql| sql.starts_with("CREATE session:⟨")),
            "{calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|sql| sql.contains("external_id = $external")),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn resolve_or_create_session_reuses_the_existing_binding() {
        let internal = ibis_db::ids::new_session_id();
        let fake = Arc::new(FakeDb::new(vec![(
            "FROM session",
            rows_of(vec![obj(vec![
                ("id", Value::from_t(internal.clone())),
                ("external_id", Value::from_t("sess-1")),
                ("harness", Value::from_t("synthetic")),
                ("branch", Value::from_t("main")),
                ("start_commit", Value::from_t("abc123")),
            ])]),
        )]));
        let service = SearchService::new(Some(fake.clone()), Some(FakeAI::new()));
        let binding = service
            .resolve_or_create_session(
                "repo:⟨proj⟩",
                "sess-1",
                "synthetic",
                "alice",
                "dev",
                "def456",
            )
            .await
            .expect("bind")
            .expect("session");
        assert!(!binding.created);
        assert_eq!(binding.id, internal);
        assert_eq!(binding.branch, "main", "bind-once keeps the first branch");
        assert_eq!(
            binding.start_commit, "abc123",
            "bind-once keeps the first capture commit"
        );
        let calls = fake.smart_calls.lock().unwrap().clone();
        assert!(
            !calls.iter().any(|sql| sql.starts_with("CREATE session:")),
            "a repeat must not mint a second row: {calls:?}"
        );
    }

    #[tokio::test]
    async fn unknown_harness_adopts_and_upgrades_the_unique_row() {
        let internal = ibis_db::ids::new_session_id();
        let fake = Arc::new(FakeDb::new(vec![
            ("LIMIT 1", rows_of(vec![])),
            (
                "LIMIT 2",
                rows_of(vec![obj(vec![
                    ("id", Value::from_t(internal.clone())),
                    ("external_id", Value::from_t("sess-1")),
                    ("harness", Value::from_t("unknown")),
                    ("branch", Value::from_t("")),
                    ("start_commit", Value::from_t("")),
                ])]),
            ),
            (
                "UPDATE session",
                rows_of(vec![obj(vec![("harness", Value::from_t("synthetic"))])]),
            ),
        ]));
        let service = SearchService::new(Some(fake.clone()), Some(FakeAI::new()));
        let binding = service
            .resolve_or_create_session("repo:⟨proj⟩", "sess-1", "synthetic", "alice", "", "")
            .await
            .expect("bind")
            .expect("session");
        assert!(!binding.created, "the placeholder row is adopted");
        assert_eq!(binding.id, internal);
        assert_eq!(binding.harness, "synthetic", "the known harness upgrades");
        let calls = fake.smart_calls.lock().unwrap().clone();
        assert!(
            calls
                .iter()
                .any(|sql| sql.starts_with(&format!("UPDATE {internal} SET harness"))),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn internal_session_id_resolves_without_minting() {
        let internal = ibis_db::ids::new_session_id();
        let fake = Arc::new(FakeDb::new(vec![(
            "WHERE id =",
            rows_of(vec![obj(vec![
                ("id", Value::from_t(internal.clone())),
                ("external_id", Value::from_t("sess-1")),
                ("harness", Value::from_t("synthetic")),
                ("branch", Value::from_t("main")),
                ("start_commit", Value::from_t("abc123")),
            ])]),
        )]));
        let service = SearchService::new(Some(fake.clone()), Some(FakeAI::new()));
        let binding = service
            .resolve_or_create_session("repo:⟨proj⟩", &internal, "synthetic", "alice", "", "")
            .await
            .expect("bind")
            .expect("session");
        assert_eq!(binding.id, internal);
        assert!(!binding.created);
        assert!(
            !fake
                .smart_calls
                .lock()
                .unwrap()
                .iter()
                .any(|sql| sql.starts_with("CREATE session:")),
            "an echoed internal id must not mint a second row"
        );
    }

    #[tokio::test]
    async fn stale_internal_session_id_is_an_error_not_a_new_row() {
        let internal = ibis_db::ids::new_session_id();
        let fake = Arc::new(FakeDb::default());
        let service = SearchService::new(Some(fake.clone()), Some(FakeAI::new()));
        let err = service
            .resolve_or_create_session("repo:⟨proj⟩", &internal, "synthetic", "alice", "", "")
            .await
            .expect_err("stale internal id");
        assert!(err.to_string().contains("does not exist"), "{err}");
        assert!(
            !fake
                .smart_calls
                .lock()
                .unwrap()
                .iter()
                .any(|sql| sql.starts_with("CREATE session:")),
            "a stale internal id must not mint a row"
        );
    }

    #[tokio::test]
    async fn two_known_harnesses_never_share_the_row() {
        let internal = ibis_db::ids::new_session_id();
        let fake = Arc::new(FakeDb::new(vec![
            ("LIMIT 1", rows_of(vec![])),
            (
                "LIMIT 2",
                rows_of(vec![obj(vec![
                    ("id", Value::from_t(internal.clone())),
                    ("external_id", Value::from_t("sess-1")),
                    ("harness", Value::from_t("opencode")),
                    ("branch", Value::from_t("")),
                    ("start_commit", Value::from_t("")),
                ])]),
            ),
        ]));
        let service = SearchService::new(Some(fake), Some(FakeAI::new()));
        let binding = service
            .resolve_or_create_session("repo:⟨proj⟩", "sess-1", "cursor", "alice", "", "")
            .await
            .expect("bind")
            .expect("session");
        assert!(binding.created, "a second known harness mints its own row");
        assert_ne!(binding.id, internal);
    }

    #[tokio::test]
    async fn resolve_session_id_never_creates_and_refuses_ambiguity() {
        let one = ibis_db::ids::new_session_id();
        let fake = Arc::new(FakeDb::new(vec![(
            "FROM session",
            rows_of(vec![obj(vec![("id", Value::from_t(one.clone()))])]),
        )]));
        let service = SearchService::new(Some(fake.clone()), Some(FakeAI::new()));
        assert_eq!(
            service
                .resolve_session_id("repo:⟨proj⟩", "sess-1")
                .await
                .unwrap(),
            Some(one.clone())
        );
        assert!(
            !fake
                .smart_calls
                .lock()
                .unwrap()
                .iter()
                .any(|sql| sql.starts_with("CREATE session:")),
            "the read path must never create"
        );

        let two = ibis_db::ids::new_session_id();
        let fake = Arc::new(FakeDb::new(vec![(
            "FROM session",
            rows_of(vec![
                obj(vec![("id", Value::from_t(one))]),
                obj(vec![("id", Value::from_t(two))]),
            ]),
        )]));
        let service = SearchService::new(Some(fake), Some(FakeAI::new()));
        assert_eq!(
            service
                .resolve_session_id("repo:⟨proj⟩", "sess-1")
                .await
                .unwrap(),
            None,
            "two harnesses reusing one external id are ambiguous"
        );
    }

    #[tokio::test]
    async fn load_session_context_echoes_the_internal_session_id() {
        let internal = ibis_db::ids::new_session_id();
        let fake = Arc::new(FakeDb::new(vec![
            (
                "FROM session",
                rows_of(vec![obj(vec![("id", Value::from_t(internal.clone()))])]),
            ),
            (
                "FROM memory",
                rows_of(vec![obj(vec![
                    ("id", Value::from_t("memory:rule")),
                    ("kind", Value::from_t("rule")),
                    ("title", Value::from_t("Use pnpm")),
                    ("content", Value::from_t("Never npm in this repo.")),
                    ("status", Value::from_t("current")),
                    ("visibility", Value::from_t("team")),
                ])]),
            ),
        ]));
        let svc = SearchService::new(Some(fake), Some(std::sync::Arc::new(NoEmbedding)));
        let session = svc
            .load_session_context(&crate::ActorContext::LOCAL, "repo:⟨proj⟩", "", "", "sess-1")
            .await
            .expect("session context");
        assert_eq!(session.session_id, internal);
        assert_eq!(session.rules.len(), 1, "the SQL-backed rule survives");
    }

    fn health_snapshot_payload(status: &str) -> Value {
        obj(vec![
            ("schema_version", Value::from_t(1i64)),
            ("generated_at", Value::from_t("2026-11-30T10:00:00Z")),
            ("scope", Value::from_t("global")),
            ("status", Value::from_t(status)),
            ("version", Value::from_t("0.3.0")),
            ("role", Value::from_t("all")),
            ("uptime_secs", Value::from_t(42i64)),
        ])
    }

    fn health_advice_row(rule: &str, severity: &str, message: &str) -> Value {
        obj(vec![
            ("rule", Value::from_t(rule)),
            ("severity", Value::from_t(severity)),
            ("status", Value::from_t("open")),
            ("scope", Value::from_t("global")),
            ("dedupe_key", Value::from_t(format!("key-{rule}"))),
            ("message", Value::from_t(message)),
            ("created_at", Value::from_t("2026-11-30T10:00:00Z")),
            ("updated_at", Value::from_t("2026-11-30T10:00:00Z")),
        ])
    }

    #[tokio::test]
    async fn session_context_carries_a_bounded_health_block() {
        let fake = Arc::new(FakeDb::new(vec![
            (
                "FROM health_snapshot",
                rows_of(vec![obj(vec![(
                    "payload",
                    health_snapshot_payload("degraded"),
                )])]),
            ),
            (
                "FROM health_advice",
                rows_of(vec![
                    health_advice_row("review_backlog", "warn", "63 pending, oldest 21d"),
                    health_advice_row("ai_degraded", "error", "provider error ratio 0.2"),
                ]),
            ),
        ]));
        let svc = SearchService::new(Some(fake), Some(std::sync::Arc::new(NoEmbedding)));
        let session = svc
            .load_session_context(&crate::ActorContext::LOCAL, "repo:⟨proj⟩", "", "", "")
            .await
            .expect("session context");
        let health = session.health.expect("health block");
        assert_eq!(
            health.status, "error",
            "the worst advice escalates the status"
        );
        assert_eq!(health.advice.len(), 2);
        assert_eq!(health.advice[0].rule, "ai_degraded");
        assert!(health.advice[0].message.len() <= 140);
        let serialized = serde_json::to_string(&health).expect("serialize");
        assert!(
            estimate_tokens(&serialized) <= SESSION_HEALTH_MAX_TOKENS,
            "health block is {} tokens: {serialized}",
            estimate_tokens(&serialized)
        );
    }

    #[tokio::test]
    async fn session_health_strips_marker_secrets_from_advice_messages() {
        let fake = Arc::new(FakeDb::new(vec![
            (
                "FROM health_snapshot",
                rows_of(vec![obj(vec![(
                    "payload",
                    health_snapshot_payload("degraded"),
                )])]),
            ),
            (
                "FROM health_advice",
                rows_of(vec![health_advice_row(
                    "review_backlog",
                    "warn",
                    "query: secret query at C:\\Users\\fabio\\secret\\marker.rs",
                )]),
            ),
        ]));
        let svc = SearchService::new(Some(fake), Some(std::sync::Arc::new(NoEmbedding)));
        let session = svc
            .load_session_context(&crate::ActorContext::LOCAL, "repo:?proj?", "", "", "")
            .await
            .expect("session context");
        let health = session.health.expect("health block");
        let serialized = serde_json::to_string(&health).expect("serialize");
        assert!(!serialized.contains("secret query"), "{serialized}");
        assert!(!serialized.contains("fabio"), "{serialized}");
        assert!(serialized.contains("[query]"), "{serialized}");
    }

    #[tokio::test]
    async fn session_context_skips_health_when_the_read_fails() {
        let mut fake = FakeDb::new(vec![(
            "FROM health_snapshot",
            rows_of(vec![obj(vec![(
                "payload",
                health_snapshot_payload("degraded"),
            )])]),
        )]);
        fake.fail_on = Some("FROM health_snapshot".to_string());
        let svc = SearchService::new(
            Some(std::sync::Arc::new(fake)),
            Some(std::sync::Arc::new(NoEmbedding)),
        );
        let session = svc
            .load_session_context(&crate::ActorContext::LOCAL, "repo:⟨proj⟩", "", "", "")
            .await
            .expect("health failure must not fail the session");
        assert!(session.health.is_none(), "fail-open: no health block");
    }

    #[tokio::test]
    async fn session_health_is_none_without_a_database() {
        let svc = SearchService::new(None, None);
        assert!(svc.session_health("repo:⟨proj⟩").await.is_none());
    }
}
