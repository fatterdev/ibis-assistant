//! Typed-memory creation: validation, governance for
//! supersession, embedding, provenance, git-bound anchoring, the git-tree
//! claim store commit (file lands BEFORE the Surreal row) and the
//! relationship transaction.
//!
//! F-002: every content-bearing field binds (`$content`, `$title`, …);
//! sanitized record identifiers (`repo:⟨…⟩`, `commit:⟨oid⟩`) and
//! IsSafeRecordID-vetted source refs stay inline.

use std::collections::HashSet;
use std::sync::OnceLock;

use ibis_db::value::Value;

use super::{
    bind, details, first_non_empty, repo_record_id, require_memory_record_id,
    validate_memory_confidence, Bindings, Memory, ES_DERIVED_FROM, ES_HAS_REASONING, ES_SUPERSEDES,
    STORE_GIT, STORE_SURREAL, TABLE_MEMORY,
};
use crate::error::{Result, SearchError};
use crate::search::SearchService;

/// Process-local repo rows already ensured by [`SearchService::add_memory`].
///
/// The old memory transaction did `UPSERT repo:<project>` on every write.
/// Under concurrent `memory_add` calls that single row is a write hotspot and
/// SurrealDB aborts the transaction with a conflict. Ensure the row once per
/// process (serialized) and keep the memory transaction on its own rows.
static ENSURED_REPOS: OnceLock<tokio::sync::Mutex<HashSet<String>>> = OnceLock::new();

/// Describes a typed memory and its graph relationships (
/// `AddMemoryParams`).
#[derive(Debug, Clone, Default)]
pub struct AddMemoryParams {
    pub project_name: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    pub status: String,
    pub confidence: Option<f64>,
    pub visibility: String,
    pub owner: String,
    pub actor: String,
    pub tags: Vec<String>,
    pub branch: String,
    pub valid_from: String,
    pub valid_until: String,

    pub provenance_agent: String,
    pub provenance_session: String,
    pub provenance_tool: String,
    pub provenance_imported_from: String,
    pub provenance_source_hash: String,
    pub provenance_source_path: String,

    // Git-bound claim anchoring (the world-state spec).
    /// Resolved working repo path; empty = skip file-based binding.
    pub workspace_root: String,
    /// `require_clean` | `worktree` | `promote_on_commit` (default worktree).
    pub anchor_mode: String,
    /// Explicit anchor; wins over derived `commit:<oid>` refs.
    pub introduced_in_oid: String,

    // Set by resolve_memory_git_anchor; emitted by append_git_bound_fields.
    pub provenance_introduced_in_oid: String,
    pub provenance_dirty: bool,
    pub provenance_worktree_hash: String,
    pub provenance_promote_on_commit: bool,

    pub derived_from: Vec<String>,
    pub supersedes: String,
    /// C7 structured attributes (per-kind rubric; validated against
    /// `memory.schema_enforcement`). `None`/null = no details.
    pub details: Option<serde_json::Value>,
    /// Precomputed embedding; empty = embed `content` via the AI provider.
    pub embedding: Vec<f64>,
    /// WQ-9 T2.4: run the dynamics ingest hook after the write (memory_add /
    /// capture_observation set it; internal/import writes keep it `false` so
    /// they stay byte-identical and side-effect free).
    pub dynamics: bool,
    /// WQ-9 T4.1: explicit tier (`fast|medium|slow`); empty = the kind/store
    /// default. Rules, constraints and git-owned claims are slow invariants and
    /// reject a conflicting explicit tier.
    pub tier: String,
    /// WQ-9 T4.1: explicit pin; `None` = the kind/store default (rules,
    /// constraints, critical gotchas and git-owned claims are pinned). An
    /// explicit `false` on an invariant is rejected.
    pub pin: Option<bool>,
    /// WQ-9 T4.1: explicit decay rate; `None` = the tier default.
    pub decay_rate: Option<f64>,
    /// WQ-9 T4.2: optional turn identity captured with an observation
    /// (dedicated `memory.turn_id`, not a `details` key).
    pub turn_id: String,
    /// WQ-13 B2: the current commit at capture time (dedicated
    /// `memory.session_commit`; kept out of `details` for the same reason as
    /// `turn_id` — a plain observation cannot carry the C8 details keys).
    pub session_commit: String,
}

/// Generates a random, deterministically-safe memory record ID client-side
/// so AddMemory can report the created ID without a
/// second round-trip to parse multi-statement transaction results.
fn new_memory_record_id() -> Result<String> {
    let random = uuid::Uuid::new_v4();
    let hex: String = random
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(ibis_db::ids::format_record_id(
        TABLE_MEMORY,
        &format!("mem_{hex}"),
    ))
}

impl SearchService {
    /// Ensures the repo row exists once per process.
    ///
    /// Every memory/reasoning writer (`add_memory`, `store_rule`, the claim
    /// store, observations) links to the same `repo:<project>` endpoint. The
    /// row used to be `UPSERT`ed inside each write transaction; under
    /// concurrent writers that single row is a write hotspot and SurrealDB
    /// aborts the transaction (`failed transaction`). Bootstrap it once,
    /// serialized, outside every write transaction (WQ-9 T5.3-R1).
    pub(crate) async fn ensure_repo_row(&self, repo_id: &str, repo_name: &str) -> Result<()> {
        let db = self.require_db()?;
        {
            let cell = ENSURED_REPOS.get_or_init(|| tokio::sync::Mutex::new(HashSet::new()));
            let mut ensured = cell.lock().await;
            if !ensured.contains(repo_id) {
                let bindings: Bindings = vec![("repo_name".into(), Value::from_t(repo_name))];
                // WQ-13 A3: `label` is the display field; the legacy
                // `repo.name` column is gone (greenfield reset).
                db.smart_query(
                    &format!("UPSERT {repo_id} SET label = $repo_name;"),
                    bind(bindings),
                )
                .await
                .map_err(|e| SearchError::other(format!("ensure repo row: {e}")))?;
                ensured.insert(repo_id.to_string());
            }
        }
        // WQ-13 B3: the automatic home scope is ensured on **every** call. The
        // `ENSURED_REPOS` cache only memoizes the repo UPSERT; a process that
        // already knew the repo before scopes existed must still create the
        // home scope. The ensure is idempotent (UNIQUE name + UNIQUE edge) and
        // never reactivates a tombstoned scope.
        if ibis_db::ids::is_repo_id(repo_id) {
            if let Err(error) = super::scope::ensure_home_scope(db.as_ref(), repo_id).await {
                tracing::warn!(
                    target: "repo_identity",
                    repo = %repo_id,
                    "home_scope_ensure_failed: {error}"
                );
            }
        }
        Ok(())
    }

    /// Creates a typed memory and links it to its repository and sources
    /// Returns the created memory's record ID
    /// (`memory:⟨mem_…⟩`).
    pub async fn add_memory(
        &self,
        actor_ctx: &crate::ActorContext,
        params: &mut AddMemoryParams,
    ) -> Result<String> {
        Ok(self.add_memory_with_outcome(actor_ctx, params).await?.0)
    }

    /// WQ-9 T2.4: the same write, plus the dynamics event the ingest hook
    /// produced (`None` when the flag is off or the event is unanchored).
    /// The hook is best-effort: a dynamics failure is logged and never rolls
    /// back the memory.
    pub async fn add_memory_with_outcome(
        &self,
        actor_ctx: &crate::ActorContext,
        params: &mut AddMemoryParams,
    ) -> Result<(
        String,
        Option<crate::memory::dynamics::ingest::DynamicsEventOutcome>,
    )> {
        let db = self.require_db()?;
        if params.content.trim().is_empty() {
            return Err(SearchError::other("memory content is required"));
        }
        if params.project_name.trim().is_empty() {
            return Err(SearchError::other("project_name is required"));
        }
        let identity = first_non_empty(&[&params.actor, &params.owner]);
        let mut actor = actor_ctx.resolve_actor(&identity);
        let trusted_actor = actor_ctx.resolve_trusted_actor(&identity);
        let mut superseded_target: Option<Memory> = None;
        let supersedes = params.supersedes.trim().to_string();
        if !supersedes.is_empty() {
            require_memory_record_id(&supersedes).map_err(|_| {
                SearchError::other(format!("invalid superseded memory id: {supersedes}"))
            })?;
            let target = self.memory_for_governance(&supersedes).await?;
            if super::is_derived_observation(&target) {
                return Err(SearchError::other(format!(
                    "observation {} is derived from its evidence; only the observation engine may supersede it (split/merge of its component)",
                    target.id
                )));
            }
            if target.visibility == "personal" && target.owner != trusted_actor {
                return Err(SearchError::other(format!(
                    "personal memory {} may be superseded only by owner {:?}; share it first",
                    target.id, target.owner
                )));
            }
            superseded_target = Some(target);
        }

        let mut kind = params.kind.trim().to_string();
        if kind.is_empty() {
            kind = "fact".to_string();
        }

        // C7: per-kind required keys (`memory.schema_enforcement`: warn
        // accepts a partial details with a log line, strict rejects).
        if let Some(details) = &params.details {
            if !details.is_null() {
                if let Err(msg) = details::validate_memory_details(&kind, details) {
                    match self.schema_enforcement {
                        details::SchemaEnforcement::Strict => {
                            return Err(SearchError::other(format!("memory_add details: {msg}")));
                        }
                        details::SchemaEnforcement::Warn => {
                            tracing::warn!("memory_add details: {msg}");
                        }
                    }
                }
            }
        }
        let mut status = params.status.trim().to_string();
        if status.is_empty() {
            status = "current".to_string();
        }
        let mut visibility = params.visibility.trim().to_lowercase();
        match visibility.as_str() {
            "" => visibility = "team".to_string(),
            "team" | "personal" => {}
            other => {
                return Err(SearchError::other(format!(
                    "visibility must be team or personal, got {other:?}"
                )));
            }
        }
        if visibility == "personal" {
            if trusted_actor.is_empty() {
                return Err(SearchError::other(
                    "personal memory requires a trusted actor identity",
                ));
            }
            actor = trusted_actor.clone();
            // `actor` rebinding is a copy below; params.owner keeps the
            // original for provenance parity.
        }
        let mut store = self.claim_store_decision(&kind, &visibility);
        if let Some(target) = &superseded_target {
            if target.store == STORE_GIT && store != STORE_GIT {
                return Err(SearchError::other(format!(
                    "git-owned claim {} can only be superseded by another git-owned claim (decision/rule/fix, team visibility); the old claim file would otherwise resurrect at ingest",
                    target.id
                )));
            }
        } // C7 governance edge: supersession stays within one kind (a decision
          // replaces a decision, never a fix); git-owned targets keep their
          // existing store-domain check below.
        if let Some(target) = &superseded_target {
            if !target.kind.trim().is_empty() && target.kind != kind {
                return Err(SearchError::other(format!(
                    "supersedes must stay within the same kind: target {} is {:?}, new memory is {:?}",
                    target.id, target.kind, kind
                )));
            }
        }
        let confidence = match params.confidence {
            Some(value) => {
                validate_memory_confidence(value)?;
                value
            }
            None => 0.7,
        };

        let embedding = self
            .memory_embedding(&params.content, Some(&params.embedding))
            .await?;

        let id = new_memory_record_id()?;
        // WQ-13 B6: a memory must belong to an assigned repo; a display name
        // is not an identity and never becomes one here.
        let Some(repo_id) = repo_record_id(&params.project_name)? else {
            return Err(SearchError::other("project_name is required"));
        };
        let valid_from_sql = if params.valid_from.trim().is_empty() {
            "time::now()".to_string()
        } else {
            "type::datetime($valid_from)".to_string()
        };

        let mut bindings: Bindings = vec![
            ("kind".into(), Value::from_t(kind.as_str())),
            ("title".into(), Value::from_t(params.title.as_str())),
            ("content".into(), Value::from_t(params.content.as_str())),
            ("status".into(), Value::from_t(status.as_str())),
            ("confidence".into(), Value::from_t(confidence)),
            ("visibility".into(), Value::from_t(visibility.as_str())),
            ("owner".into(), Value::from_t(actor.as_str())),
            (
                "tags".into(),
                Value::from_t(
                    params
                        .tags
                        .iter()
                        .map(|t| Value::from_t(t.as_str()))
                        .collect::<Vec<Value>>(),
                ),
            ),
            ("branch".into(), Value::from_t(params.branch.as_str())),
            (
                "embedding".into(),
                crate::commit_meaning::f64_vec_value(&embedding),
            ),
        ];
        if !params.valid_from.trim().is_empty() {
            bindings.push(("valid_from".into(), Value::from_t(params.valid_from.trim())));
        }
        let mut fields: Vec<String> = vec![
            "kind = $kind".to_string(),
            "title = $title".to_string(),
            "content = $content".to_string(),
            "status = $status".to_string(),
            "confidence = $confidence".to_string(),
            "visibility = $visibility".to_string(),
            "owner = $owner".to_string(),
            "tags = $tags".to_string(),
            "branch = $branch".to_string(),
            format!("project = {repo_id}"),
            format!("valid_from = {valid_from_sql}"),
            "embedding = $embedding".to_string(),
            "created_at = time::now()".to_string(),
            "updated_at = time::now()".to_string(),
        ];
        if !params.valid_until.trim().is_empty() {
            bindings.push((
                "valid_until".into(),
                Value::from_t(params.valid_until.trim()),
            ));
            fields.push("valid_until = type::datetime($valid_until)".to_string());
        }
        let anchor_hash = self.resolve_memory_provenance_from_sources(params).await?;
        self.resolve_memory_git_anchor(params).await?;
        append_provenance_fields(&mut fields, &mut bindings, params);
        // WQ-9 T3.4: persist the source's structural anchor so a later ingest
        // can compare the memory against the current source_file without
        // re-reading the AST. Additive: absent when the source has no anchor.
        if let Some(anchor_hash) = anchor_hash {
            if !anchor_hash.trim().is_empty() {
                bindings.push(("anchor_hash".into(), Value::from_t(anchor_hash.trim())));
                fields.push("anchor_hash = $anchor_hash".to_string());
            }
        }
        append_git_bound_fields(&mut fields, &mut bindings, params);
        // C7: structured details ride dotted fields (bound values, identifier
        // paths) — `details.scope = $det_0`, nested keys flatten.
        if let Some(details_value) = &params.details {
            if !details_value.is_null() {
                let detail_fields = details::details_fields(details_value)
                    .map_err(|e| SearchError::other(format!("memory_add details: {e}")))?;
                for (idx, (path, value)) in detail_fields.into_iter().enumerate() {
                    let var = format!("det_{idx}");
                    bindings.push((var.clone(), value));
                    fields.push(format!("details.{path} = ${var}"));
                }
            }
        }

        // WQ-9 T4.1: parse and validate the explicit dynamics knobs BEFORE the
        // claim file commit; an invalid tier/pin must not leave a claim file
        // without its DB row.
        let kind_lower = kind.trim().to_lowercase();
        let explicit_tier = if params.tier.trim().is_empty() {
            None
        } else {
            Some(match params.tier.trim().to_lowercase().as_str() {
                "fast" => ibis_db::tables::MemoryTier::Fast,
                "medium" => ibis_db::tables::MemoryTier::Medium,
                "slow" => ibis_db::tables::MemoryTier::Slow,
                other => {
                    return Err(SearchError::other(format!(
                        "memory tier must be fast, medium or slow, got {other:?}"
                    )))
                }
            })
        };
        // A git-eligible kind is only a real git-owned claim when the writer
        // and workspace are available; otherwise `commit_claim_for_memory`
        // falls back to Surreal and an explicit tier is legitimate.
        let will_commit_claim = store.eq_ignore_ascii_case(STORE_GIT)
            && self.claim_writer.is_some()
            && !params.workspace_root.trim().is_empty();
        let invariant_intent =
            matches!(kind_lower.as_str(), "rule" | "constraint") || will_commit_claim;
        if invariant_intent {
            if let Some(tier) = explicit_tier {
                if tier != ibis_db::tables::MemoryTier::Slow {
                    return Err(SearchError::other(
                        "rules, constraints and git-owned claims are slow invariants; their tier cannot be overridden",
                    ));
                }
            }
            if params.pin == Some(false) {
                return Err(SearchError::other(
                    "rules, constraints, critical gotchas and git-owned claims are pinned by invariant; pin=false is not allowed",
                ));
            }
        }
        if let Some(rate) = params.decay_rate {
            if !rate.is_finite() || rate < 0.0 {
                return Err(SearchError::other(
                    "memory decay_rate must be a finite non-negative number",
                ));
            }
        }

        // Git-tree claim store (the addendum): commit the claim file BEFORE
        // the Surreal row so the repo stays SoT — a DB failure leaves the
        // file to be reconciled by the next IndexClaimStore pass, never the
        // reverse. The claims commit overrides anchoring: I(m) comes
        // from file history.
        if store == STORE_GIT {
            let (claim_oid, policy_applied) = self
                .commit_claim_for_memory(params, &id, &visibility, superseded_target.as_ref())
                .await?;
            if !claim_oid.is_empty() {
                fields.push(format!("introduced_in_oid = '{claim_oid}'"));
                fields.push(format!(
                    "provenance.introduced_in_commit = {}",
                    ibis_db::ids::format_record_id("commit", &claim_oid)
                ));
                if !policy_applied.is_empty() {
                    bindings.push((
                        "policy_applied".into(),
                        Value::from_t(policy_applied.as_str()),
                    ));
                    fields.push("policy_applied = $policy_applied".to_string());
                }
            } else {
                store = STORE_SURREAL.to_string();
            }
        }
        fields.push(format!("store = '{store}'"));

        // WQ-9 T4.1: the writer owns the tier/pin/decay defaults. Observations
        // enter the fast loop, rules/constraints and git-owned claims are slow
        // invariants, everything else is medium. Invariants are pinned and may
        // not be downgraded by an explicit argument; a custom decay rate wins
        // over the tier default. The explicit tier/pin were validated above,
        // before the claim-file commit; `store` is final here (a missing claim
        // writer falls back to Surreal).
        let invariant = matches!(kind_lower.as_str(), "rule" | "constraint")
            || store.eq_ignore_ascii_case(STORE_GIT);
        let tier = explicit_tier
            .unwrap_or_else(|| crate::memory::dynamics::default_tier_for(&kind, &store));
        if invariant && tier != ibis_db::tables::MemoryTier::Slow {
            return Err(SearchError::other(
                "rules, constraints and git-owned claims are slow invariants; their tier cannot be overridden",
            ));
        }
        let default_pinned =
            crate::memory::dynamics::default_pinned(&kind, &store, params.details.as_ref());
        let pinned = match params.pin {
            Some(false) if default_pinned => {
                return Err(SearchError::other(
                    "rules, constraints, critical gotchas and git-owned claims are pinned by invariant; pin=false is not allowed",
                ))
            }
            Some(value) => value,
            None => default_pinned,
        };
        let decay_rate = params
            .decay_rate
            .unwrap_or_else(|| crate::memory::dynamics::default_decay_rate(tier));
        bindings.push(("memory_tier".into(), Value::from_t(tier.as_str())));
        bindings.push(("pinned".into(), Value::from_t(pinned)));
        bindings.push(("decay_rate".into(), Value::from_t(decay_rate)));
        fields.push("memory_tier = $memory_tier".to_string());
        fields.push("pinned = $pinned".to_string());
        fields.push("decay_rate = $decay_rate".to_string());
        if !params.turn_id.trim().is_empty() {
            bindings.push(("turn_id".into(), Value::from_t(params.turn_id.trim())));
            fields.push("turn_id = $turn_id".to_string());
        }
        if !params.session_commit.trim().is_empty() {
            bindings.push((
                "session_commit".into(),
                Value::from_t(params.session_commit.trim()),
            ));
            fields.push("session_commit = $session_commit".to_string());
        }

        self.ensure_repo_row(&repo_id, &params.project_name).await?;
        let mut query = String::from("BEGIN TRANSACTION;\n");
        // D17 R4: the repo endpoint is ensured before the transaction; the
        // transaction only creates the memory row and its typed edges. WQ-13
        // B6.1: ownership is the scalar `project` field, not a graph edge.
        query.push_str(&format!(
            "LET $mem = CREATE {id} SET {};\n",
            fields.join(", ")
        ));
        for source in &params.derived_from {
            let source = source.trim();
            if ibis_db::ids::is_safe_record_id(source) {
                query.push_str(&format!(
                    "RELATE $mem->{ES_DERIVED_FROM}->{source} SET last_coactivated_at = time::now(), last_decay_at = time::now();\n"
                ));
            }
        }
        let supersedes = params.supersedes.trim().to_string();
        if ibis_db::ids::is_safe_record_id(&supersedes) {
            query.push_str(&format!("RELATE $mem->{ES_SUPERSEDES}->{supersedes};\n"));
            let old_set = self.supersede_old_set(&params.workspace_root).await;
            query.push_str(&format!("UPDATE {supersedes} SET {old_set};\n"));
        }
        query.push_str("COMMIT TRANSACTION;");

        db.smart_query(&query, bind(bindings))
            .await
            .map_err(|e| SearchError::other(format!("add memory: {e}")))?;

        // WQ-9 T2.4: the memory row is committed; the dynamics hook is
        // additive and best-effort (a failure is logged, never rolled back).
        let dynamics = if params.dynamics {
            let embedding: Vec<f32> = embedding.iter().map(|value| *value as f32).collect();
            let path = params.provenance_source_path.trim();
            let dynamics_input = crate::memory::dynamics::ingest::DynamicsEventInput {
                project: &params.project_name,
                visibility: &visibility,
                owner: &actor,
                kind: &kind,
                path: (!path.is_empty()).then_some(path),
                workstream: None,
                issue: None,
                session_key: Some(params.provenance_session.as_str()),
                embedding: &embedding,
                derived_from: &params.derived_from,
                structural: None,
                ticket: None,
                source_user: params.provenance_agent.trim().eq_ignore_ascii_case("user"),
            };
            match crate::memory::dynamics::ingest::run_event(
                db.as_ref(),
                &self.dynamics,
                Some(self.buffer.as_ref()),
                embedding.len(),
                &dynamics_input,
            )
            .await
            {
                Ok(Some(mut outcome)) => {
                    // T4.1: the tool payload advertises the writer's tier, not
                    // the pre-T4.1 placeholder.
                    outcome.tier = tier.as_str();
                    // Shadow never writes (the ingest hook itself is read-only
                    // there). Enforce initializes the residual-surprise EMA
                    // from the first event's surprise instead of leaving the
                    // DDL 1.0 forever; later access sweeps lower it further.
                    if self.dynamics.is_enforce() {
                        if let (Some(surprise), Some(momentum)) =
                            (outcome.combined_surprise, outcome.momentum)
                        {
                            let mut vars: Bindings = Vec::new();
                            vars.push(("s".into(), Value::from_t(surprise.clamp(0.0, 1.0))));
                            vars.push(("m".into(), Value::from_t(momentum.clamp(0.0, 1.0))));
                            if let Err(err) = db
                                .smart_query(
                                    &format!(
                                        "UPDATE {id} SET surprise_score = $s, momentum_acc = $m, \
                                         residual_surprise = $s, surprise_updated_at = time::now();"
                                    ),
                                    bind(vars),
                                )
                                .await
                            {
                                tracing::warn!("memory dynamics row update failed for {id}: {err}");
                            }
                        }
                    }
                    Some(outcome)
                }
                Ok(None) => None,
                Err(err) => {
                    tracing::warn!("memory dynamics ingest hook failed for {id}: {err}");
                    None
                }
            }
        } else {
            None
        };
        Ok((id, dynamics))
    }

    /// `memoryEmbedding: precomputed embedding wins; otherwise embed the
    /// content (F-002: embeddings never interpolate, they bind).
    pub(crate) async fn memory_embedding(
        &self,
        content: &str,
        precomputed: Option<&Vec<f64>>,
    ) -> Result<Vec<f64>> {
        if let Some(pre) = precomputed {
            if !pre.is_empty() {
                return Ok(pre.clone());
            }
        }
        let ai = self
            .ai
            .as_ref()
            .ok_or_else(|| SearchError::Embedding("AI provider not configured".into()))?;
        let vec = ai
            .embed_text(content)
            .await
            .map_err(|e| SearchError::wrap("embedding failed", e))?;
        Ok(crate::search::float32_to_f64(&vec))
    }

    /// `resolveMemoryProvenanceFromSources: fills source_hash/source_path and
    /// the WQ-9 T3.4 structural anchor from derived_from source_file refs when
    /// the caller omitted them (the anchor is persisted even when the hashes
    /// were supplied, so structural invalidation has a baseline).
    async fn resolve_memory_provenance_from_sources(
        &self,
        params: &mut AddMemoryParams,
    ) -> Result<Option<String>> {
        if self.db.is_none() {
            return Ok(None);
        }
        let mut need_hash = params.provenance_source_hash.trim().is_empty();
        let mut need_path = params.provenance_source_path.trim().is_empty();
        let mut anchor_hash: Option<String> = None;
        let mut need_anchor = true;
        let db = self.db.as_ref().unwrap();
        for source in &params.derived_from {
            let source = source.trim();
            if !source.starts_with("source_file:") || !ibis_db::ids::is_safe_record_id(source) {
                continue;
            }
            let sql = format!("SELECT hash, path, rel_path, anchor_hash FROM {source};");
            let outcome = db.execute(&sql).await.map_err(|e| {
                SearchError::other(format!("resolve provenance from {source}: {e}"))
            })?;
            let Some(rows_values) = crate::rows::normalize_rows(&outcome) else {
                continue;
            };
            let objects = crate::rows::object_rows(&rows_values);
            let Some(row) = objects.first() else {
                continue;
            };
            if need_hash {
                let hash = crate::rows::scalar_string(crate::rows::field(row, "hash"))
                    .trim()
                    .to_string();
                if !hash.is_empty() {
                    params.provenance_source_hash = hash;
                    need_hash = false;
                }
            }
            if need_path {
                let mut path = crate::rows::scalar_string(crate::rows::field(row, "path"))
                    .trim()
                    .to_string();
                if path.is_empty() {
                    path = crate::rows::scalar_string(crate::rows::field(row, "rel_path"))
                        .trim()
                        .to_string();
                }
                if !path.is_empty() {
                    params.provenance_source_path = path;
                    need_path = false;
                }
            }
            if need_anchor {
                let anchor = crate::rows::scalar_string(crate::rows::field(row, "anchor_hash"))
                    .trim()
                    .to_string();
                if !anchor.is_empty() {
                    anchor_hash = Some(anchor);
                    need_anchor = false;
                }
            }
            if !need_hash && !need_path && !need_anchor {
                break;
            }
        }
        Ok(anchor_hash)
    }

    /// Writes the reasoning outcome memory + legacy reinforcement transaction
    /// (`SaveReasoningOutcome, from ). The typed memory is
    /// written before the legacy semantic/reinforcement transaction so a
    /// failed AddMemory leaves no partial reinforce state.
    pub async fn save_reasoning_outcome(
        &self,
        actor_ctx: &crate::ActorContext,
        repo_name: &str,
        question: &str,
        outcome_text: &str,
        useful_sources: &[String],
    ) -> Result<()> {
        if self.db.is_none() {
            return Err(SearchError::DatabaseNotConnected);
        }
        let full_text = format!("Question: {question}\nOutcome: {outcome_text}");
        let ai = self
            .ai
            .as_ref()
            .ok_or_else(|| SearchError::Embedding("AI provider not configured".into()))?;
        let vec = ai
            .embed_text(&full_text)
            .await
            .map_err(|e| SearchError::wrap("embedding failed", e))?;

        let mut safe_sources: Vec<String> = Vec::with_capacity(useful_sources.len());
        for source_id in useful_sources {
            let source_id = source_id.trim();
            if !ibis_db::ids::is_safe_record_id(source_id) {
                continue;
            }
            safe_sources.push(source_id.to_string());
        }

        // 1. Typed memory first (reuses the embedding; no second AI round-trip).
        let confidence = 0.6;
        self.add_memory(
            actor_ctx,
            &mut AddMemoryParams {
                project_name: repo_name.to_string(),
                kind: "reasoning".to_string(),
                content: full_text,
                confidence: Some(confidence),
                visibility: "team".to_string(),
                derived_from: safe_sources.clone(),
                provenance_tool: "save_reasoning_outcome".to_string(),
                embedding: crate::search::float32_to_f64(&vec),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| SearchError::wrap("link reasoning memory", e))?;

        // 2. Legacy semantic + structural reinforcement.
        let Some(repo_id) = repo_record_id(repo_name)? else {
            return Err(SearchError::other("repo_name is required"));
        };
        self.run_reasoning_transaction(
            &repo_id,
            repo_name,
            question,
            outcome_text,
            &vec,
            &safe_sources,
        )
        .await
    }

    /// Legacy reasoning + reinforcement transaction (question/outcome/vector
    /// bind as `$question`/`$outcome`/`$vec` — F-002).
    async fn run_reasoning_transaction(
        &self,
        repo_id: &str,
        repo_name: &str,
        question: &str,
        outcome_text: &str,
        vec: &[f32],
        safe_sources: &[String],
    ) -> Result<()> {
        // Memoized: the endpoint normally exists already (`save_reasoning_outcome`
        // writes the typed memory first). Keeping the guard here makes the
        // function safe on its own.
        self.ensure_repo_row(repo_id, repo_name).await?;
        let db = self.require_db()?;
        let mut query = String::from("BEGIN TRANSACTION;\n");
        // WQ-9 T5.3-R1: the repo endpoint is ensured outside the transaction;
        // the shared `repo` row is never written here (the `has_reasoning`
        // edge is no longer materialized on the repo side either).
        query.push_str(
            "LET $reas = CREATE reasoning SET question = $question, outcome = $outcome, embedding = $vec;\n",
        );
        query.push_str(&format!("RELATE {repo_id}->{ES_HAS_REASONING}->$reas;\n"));
        const DELTA: &str = "0.2";
        for source_id in safe_sources {
            query.push_str(&format!(
                "UPDATE changed SET usage_weight = (usage_weight OR 1.0) + {DELTA} WHERE out = {source_id};\n"
            ));
            query.push_str(&format!(
                "UPDATE implements SET usage_weight = (usage_weight OR 1.0) + {DELTA} WHERE out = {source_id};\n"
            ));
            // WQ-9 T0.1: no `access_count`/`last_accessed` write on the
            // source row. Those dynamics fields live only on `memory` /
            // `reasoning` (T1.1) and a `file_chunk`/AST source is not a
            // decayable node — the legacy UPDATE made SCHEMAFULL writes fail.
        }
        query.push_str("COMMIT TRANSACTION;\n");

        let mut bindings = ibis_db::executor::Vars::new();
        bindings.insert("question".into(), Value::from_t(question));
        bindings.insert("outcome".into(), Value::from_t(outcome_text));
        bindings.insert("vec".into(), crate::commit_meaning::vec_value(vec));
        db.smart_query(&query, bindings)
            .await
            .map_err(|e| SearchError::other(e.to_string()))?;
        Ok(())
    }

    /// `AddCollaborativeMemory: typed back-compat wrapper.
    pub async fn add_collaborative_memory(
        &self,
        actor_ctx: &crate::ActorContext,
        repo_name: &str,
        memory_text: &str,
        precomputed_embedding: Vec<f64>,
    ) -> Result<()> {
        self.add_memory(
            actor_ctx,
            &mut AddMemoryParams {
                project_name: repo_name.to_string(),
                kind: "fact".to_string(),
                content: memory_text.to_string(),
                visibility: "team".to_string(),
                embedding: precomputed_embedding,
                ..Default::default()
            },
        )
        .await
        .map(|_| ())
    }
}

/// `appendProvenanceFields.
fn append_provenance_fields(
    fields: &mut Vec<String>,
    bindings: &mut Bindings,
    params: &AddMemoryParams,
) {
    let items = [
        ("agent", params.provenance_agent.as_str()),
        ("session", params.provenance_session.as_str()),
        ("tool", params.provenance_tool.as_str()),
        ("imported_from", params.provenance_imported_from.as_str()),
        ("source_hash", params.provenance_source_hash.as_str()),
        ("source_path", params.provenance_source_path.as_str()),
    ];
    for (idx, (name, value)) in items.iter().enumerate() {
        if value.trim().is_empty() {
            continue;
        }
        let var = format!("prov_{idx}");
        bindings.push((var.clone(), Value::from_t(*value)));
        fields.push(format!("provenance.{name} = ${var}"));
    }
}

/// `appendGitBoundFields: emits the git-bound claim fields
/// (the world-state spec). Oids are git/DB-verified full hashes at
/// this point, so the `commit:⟨oid⟩` record literal stays inline
/// (identifier rule); the oid itself also binds for the scalar column.
fn append_git_bound_fields(
    fields: &mut Vec<String>,
    bindings: &mut Bindings,
    params: &AddMemoryParams,
) {
    let oid = params.provenance_introduced_in_oid.trim();
    if !oid.is_empty() {
        bindings.push(("introduced_oid".into(), Value::from_t(oid)));
        fields.push("introduced_in_oid = $introduced_oid".to_string());
        fields.push(format!(
            "provenance.introduced_in_commit = {}",
            ibis_db::ids::format_record_id("commit", oid)
        ));
    }
    if params.provenance_dirty {
        fields.push("provenance.dirty = true".to_string());
        let h = params.provenance_worktree_hash.trim();
        if !h.is_empty() {
            bindings.push(("worktree_hash".into(), Value::from_t(h)));
            fields.push("provenance.worktree_hash = $worktree_hash".to_string());
        }
        if params.provenance_promote_on_commit {
            fields.push("provenance.promote_on_commit = true".to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{fake_ai, obj, rows_of, FakeDb};
    use ibis_db::value::Value;
    use std::sync::Arc;

    fn service_with(fake: Arc<FakeDb>) -> SearchService {
        SearchService::new(Some(fake), Some(fake_ai()))
    }

    fn decision_params(details: serde_json::Value) -> AddMemoryParams {
        AddMemoryParams {
            project_name: "repo:⟨proj⟩".to_string(),
            kind: "decision".to_string(),
            content: "billing decision".to_string(),
            visibility: "team".to_string(),
            details: Some(details),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn add_memory_emits_details_as_dotted_bound_fields() {
        let fake = Arc::new(FakeDb::default());
        let svc = service_with(fake.clone());
        let mut params = decision_params(serde_json::json!({
            "scope": "billing",
            "alternatives": ["cache", "batch"]
        }));
        // A project id no other test uses: `ensure_repo_row` is memoized per
        // process, so a shared name would make this assertion order-dependent.
        params.project_name = "repo:⟨proj_details_dotted⟩".to_string();
        let id = svc
            .add_memory(&crate::ActorContext::LOCAL, &mut params)
            .await
            .expect("add");
        assert!(id.starts_with("memory:"));
        let sql = fake.smart_calls.lock().unwrap().join("\n");
        assert!(sql.contains("details.scope = $det_"), "{sql}");
        assert!(sql.contains("details.alternatives = $det_"), "{sql}");
        let calls = fake.smart_calls.lock().unwrap();
        let txn = calls
            .iter()
            .find(|call| call.contains("BEGIN TRANSACTION"))
            .expect("memory transaction");
        assert!(
            !txn.contains("UPSERT repo:"),
            "the repo row must be ensured outside the memory transaction: {txn}"
        );
        assert!(
            calls.iter().any(|call| call.contains("UPSERT repo:")),
            "the repo row is ensured before the transaction"
        );
        let vars = fake.smart_vars.lock().unwrap();
        assert!(
            vars.iter().any(|v| v
                .values()
                .any(|val| matches!(val, Value::String(s) if s == "billing"))),
            "the details value binds (F-002)"
        );
    }

    #[tokio::test]
    async fn strict_enforcement_rejects_missing_required_details() {
        let fake = Arc::new(FakeDb::default());
        let mut svc = service_with(fake);
        svc.schema_enforcement = details::SchemaEnforcement::Strict;
        let mut params = decision_params(serde_json::json!({"tradeoffs": "x"}));
        let err = svc
            .add_memory(&crate::ActorContext::LOCAL, &mut params)
            .await
            .expect_err("strict rejects");
        assert!(err.to_string().contains("scope"), "{err}");
    }

    #[tokio::test]
    async fn warn_enforcement_accepts_partial_details() {
        let fake = Arc::new(FakeDb::default());
        let svc = service_with(fake);
        let mut params = decision_params(serde_json::json!({"tradeoffs": "x"}));
        svc.add_memory(&crate::ActorContext::LOCAL, &mut params)
            .await
            .expect("warn accepts the partial details");
    }

    #[tokio::test]
    async fn supersedes_must_share_the_kind() {
        let fake = Arc::new(FakeDb::new(vec![(
            "SELECT * FROM memory:mem_old",
            rows_of(vec![obj(vec![
                ("id", Value::from_t("memory:mem_old")),
                ("kind", Value::from_t("fix")),
                ("content", Value::from_t("old fix")),
                ("status", Value::from_t("current")),
                ("confidence", Value::from_t(0.7f64)),
                ("visibility", Value::from_t("team")),
                ("owner", Value::from_t("unknown")),
            ])]),
        )]));
        let svc = service_with(fake);
        let mut params = AddMemoryParams {
            project_name: "repo:⟨proj⟩".into(),
            kind: "decision".into(),
            content: "new".into(),
            supersedes: "memory:mem_old".into(),
            ..Default::default()
        };
        let err = svc
            .add_memory(&crate::ActorContext::LOCAL, &mut params)
            .await
            .expect_err("kind mismatch");
        assert!(err.to_string().contains("same kind"), "{err}");
    }
}
