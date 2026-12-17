//! Sleeptime memory consolidation (
//! ).

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::DateTime;
use serde::{Deserialize, Serialize};

use ibis_ai::decide::{decide_with_hint, DecideAnswer, DecideQuestion};
use ibis_ai::types::GenerationConfig;
use ibis_db::executor::Executor;
use ibis_db::value::{Embedding, RecordId, SurrealValue, Value, F64};
use ibis_search::search::SearchService;

use crate::raft::Optimizer;
use crate::session_extract::{
    build_session_extract_prompt, digest_has_explicit_intent, parse_session_extract_response,
    redact_extracted_memory, review_state_with_context, validate_extracted_memory, ExtractedMemory,
    SessionCandidate, MAX_SESSION_MEMORIES,
};
use crate::store::DbCostStore;
use crate::tasks::PassCheckpoint;

const DEFAULT_CONSOLIDATION_ITEMS: usize = 20;
const NOISE_RETENTION: &str = "7d";

/// WQ-12 T0.4: hard cap for a client-surface one-shot pass (the plugin child
/// fallback). The daemon loop keeps its own per-project budget; a client can
/// never drain more than this many observations in one pass.
pub const MAX_ONE_SHOT_ITEMS: usize = 5;

/// Minimum cosine similarity for a duplicate candidate to reach the
/// distillation prompt (C9): candidates scoring below it are dropped
/// post-query, so irrelevant rows never push the model toward bad merges.
/// Overridable via `ai.consolidation.dup_similarity_min`.
pub(crate) const DUP_SIMILARITY_MIN: f64 = 0.80;

/// D10 per-task routing: distillation is a mid-tier local task (cloud
/// fallback preserved by the `local:` base). Personal observations keep the
/// no-cloud guarantee through the `local_only:` base.
const CONSOLIDATION_ROUTE_HINT: &str = "local:M";
const CONSOLIDATION_PERSONAL_ROUTE_HINT: &str = "local_only:M";

/// D11: bounded-decision question id and rubric version. The calibration
/// dataset (`evaluations/decisions/cases.yaml`) pins the version — a rubric
/// change requires a new dataset.
pub const IS_NOISE_QUESTION_ID: &str = "is_noise";
pub const IS_NOISE_RUBRIC_VERSION: &str = "is_noise.v1";

/// D11 shadow-mode routing: the measurement must run on the tier-S local
/// model. A cloud fallback would calibrate a different model and spend cloud
/// budget; `local_only` also enforces the L3 edge case (missing tier-S model
/// → skip shadow, log once).
const DECIDE_SHADOW_ROUTE_HINT: &str = "local_only:S";

const VALID_CONSOLIDATION_KINDS: [&str; 9] = [
    "decision",
    "fix",
    "constraint",
    "rule",
    "gotcha",
    "design",
    "fact",
    "working_state",
    "reasoning",
];

/// The AI classification verdict.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConsolidationDecision {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub confidence: f64,
    #[serde(default, rename = "merge_with")]
    pub merge_with: String,
    #[serde(default, rename = "valid_until")]
    pub valid_until: String,
    /// C7 structured attributes (per-kind rubric); null when the model
    /// omitted them.
    #[serde(default)]
    pub details: serde_json::Value,
    /// WQ-9 T2.5: the reflection verdict for the top-down invariant
    /// (`violated` | `holds` | `obsolete` | empty when there was none).
    #[serde(default, rename = "invariant_status")]
    pub invariant_status: String,
}

/// D11 shadow-mode record: what the bounded decision would have answered next
/// to the generative verdict. Logged under the `decide_shadow` target; the
/// consolidation behavior never changes while shadow mode is on.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DecideShadow {
    pub observation_id: String,
    pub rubric: String,
    /// The generative action (`noise` | `create` | `merge`).
    pub decision_llm: String,
    /// The bounded decision's highest-probability option.
    pub best: String,
    pub probs: BTreeMap<String, f64>,
    pub confidence: f64,
    /// `decision_llm == "noise"` matches `best == "noise"`.
    pub agreement: bool,
}

/// One candidate observation row.
#[derive(Debug, Clone, Default)]
pub struct ConsolidationObservation {
    pub id: String,
    /// Stored title (empty for raw `capture_observation` rows); the
    /// deterministic pre-match falls back to the first content line (C9).
    pub title: String,
    pub content: String,
    pub embedding: Option<Embedding>,
    pub confidence: f64,
    pub owner: String,
    pub visibility: String,
    /// WQ-12 T1.2: `details.capture` (`session_delta` for a harness digest).
    pub capture: String,
    /// WQ-12 T1.2: `details.capture_hash` of a session digest.
    pub capture_hash: String,
    /// WQ-12 T1.2: `provenance.session` of the source digest.
    pub session: String,
}

/// WQ-12 T1.2: one session extraction pass result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionExtractReport {
    /// Typed memories persisted.
    pub memories: usize,
    /// `noise` candidates the model emitted.
    pub noise: usize,
    /// Candidates dropped by validation or a failed write.
    pub dropped: usize,
    /// The source digest was archived after a successful extraction.
    pub archived: bool,
}

/// One same-topic memory candidate offered to the distillation prompt
///
#[derive(Debug, Clone, Default, Serialize)]
pub struct DuplicateMemory {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    pub score: f64,
}

/// WQ-9 T2.5: one memory offered to the reflection prompt.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ReflectionCandidate {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    /// `provenance.source_path` when present (directory-anchored clusters).
    pub source_path: String,
    /// `provenance.session` when present (session-anchored clusters).
    pub session: String,
}

/// `SELECT id, kind, title, content, provenance.source_path AS source_path,
/// provenance.session AS session …` row projection.
#[derive(Debug, Clone, SurrealValue)]
struct ReflectionMemoryRow {
    id: Option<RecordId>,
    kind: Option<String>,
    title: Option<String>,
    content: Option<String>,
    source_path: Option<String>,
    session: Option<String>,
}

/// `SELECT id, kind, title, content, structural_state FROM memory …` row
/// projection for the top-down invariant.
#[derive(Debug, Clone, SurrealValue)]
struct ReflectionInvariantRow {
    id: Option<RecordId>,
    kind: Option<String>,
    title: Option<String>,
    content: Option<String>,
    structural_state: Option<String>,
}

/// The invariant a top-down reflection must verify or update.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ReflectionInvariant {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    pub structural_state: String,
}

/// WQ-9 T2.5: the cluster summary the reflection prompt carries.
#[derive(Debug, Clone, Default)]
pub struct ReflectionCluster {
    pub cluster_id: String,
    /// WQ-13 B6: the assigned repo id the cluster row carries; the candidate
    /// query uses it verbatim (never a name-derived one).
    pub repo_id: String,
    pub project: String,
    pub scope: String,
    pub anchor_kind: String,
    pub anchor_key: String,
    pub anchor: String,
    pub kind: String,
    pub surprise_mean: f64,
    pub momentum_acc: f64,
    pub member_count: i64,
    pub cooldown_secs: u64,
}

/// `SELECT id, title, content, embedding, confidence, owner, visibility FROM memory …`
/// row projection.
#[derive(Debug, Clone, SurrealValue)]
struct ObservationRow {
    id: Option<RecordId>,
    title: Option<String>,
    content: Option<String>,
    embedding: Option<Embedding>,
    confidence: Option<F64>,
    owner: Option<String>,
    visibility: Option<String>,
    /// WQ-12 T1.2: `details.capture` (`session_delta` for a harness digest).
    capture: Option<String>,
    /// WQ-12 T1.2: `details.capture_hash` of the digest.
    capture_hash: Option<String>,
    /// WQ-12 T1.2: `provenance.session` of the digest.
    session: Option<String>,
    /// WQ-12 T1.1: fast/queued rank (`0` = fast path, `1` = slow queue).
    /// Projected only for the deterministic ORDER BY.
    capture_rank: Option<i64>,
}

/// Duplicate-candidate row projection (includes the cosine `score` alias).
#[derive(Debug, Clone, SurrealValue)]
struct DuplicateRow {
    id: Option<RecordId>,
    kind: Option<String>,
    title: Option<String>,
    content: Option<String>,
    visibility: Option<String>,
    owner: Option<String>,
    score: Option<F64>,
}

/// `SELECT project FROM memory … GROUP BY project` row projection.
#[derive(Debug, Clone, SurrealValue)]
struct ProjectRow {
    project: Option<RecordId>,
}

/// The `project = …` predicate for an assigned repo reference (WQ-13 B6).
///
/// `None` = no filter (empty input); `Some("false")` = a display name, which
/// is not an identity and must select **nothing** (never a name-derived id
/// and never an unfiltered pass over every repo).
pub(crate) fn project_filter_sql(project: &str) -> Option<String> {
    let project = project.trim();
    if project.is_empty() {
        return None;
    }
    Some(match ibis_db::ids::canonical_repo_ref(project) {
        Some(repo_id) => format!("project = {repo_id}"),
        None => "false".to_string(),
    })
}

impl Optimizer {
    /// Drains raw observations oldest-first. Routes the distillation to the
    /// tier-M local model (`local:M`, cloud fallback preserved; personal
    /// observations stay `local_only:M`), distills durable typed memories,
    /// merges semantic duplicates, and gives routine noise a short stale
    /// lifetime.
    pub async fn consolidate_loop(
        &self,
        project_name: &str,
        max_items: usize,
        checkpoint: Option<&dyn PassCheckpoint>,
    ) -> Result<(), String> {
        self.consolidate_loop_with_similarity(project_name, max_items, checkpoint, None)
            .await
    }

    /// F6: one consolidation pass with an explicit duplicate floor. `None`
    /// keeps the optimizer's configured `dup_similarity_min` (the daemon
    /// loop, default 0.80); `Some(0.90)` is the safe bar the explicit
    /// `memory_consolidate` tool snapshots in its task params. The value is
    /// clamped to [0.0, 1.0] here, so a malformed caller cannot disable the
    /// duplicate filter.
    pub async fn consolidate_loop_with_similarity(
        &self,
        project_name: &str,
        max_items: usize,
        checkpoint: Option<&dyn PassCheckpoint>,
        similarity_min: Option<f64>,
    ) -> Result<(), String> {
        let similarity_min = similarity_min
            .unwrap_or(self.dup_similarity_min)
            .clamp(0.0, 1.0);
        let db = self.db.as_ref().ok_or("database not connected")?;
        if self.ai.is_none() {
            return Err("AI provider not configured".to_string());
        }
        let max_items = if max_items == 0 {
            DEFAULT_CONSOLIDATION_ITEMS
        } else {
            max_items
        };

        let observations = self
            .select_observations(db, project_name, max_items)
            .await?;
        tracing::info!(
            "ConsolidateLoop: {} candidate observations for {}",
            observations.len(),
            project_name
        );
        if let Some(cp) = checkpoint {
            cp.items_total(observations.len());
        }

        let memory_service: Option<Arc<SearchService>> = match &self.search {
            Some(s) => Some(s.clone()),
            None => self
                .ai
                .as_ref()
                .map(|ai| Arc::new(SearchService::new(self.db.clone(), Some(ai.clone())))),
        };
        // D11: a failing decide shadow disables the measurement for the rest
        // of the pass (missing tier-S model, malformed output) and logs once.
        let mut shadow_skipped = false;
        let mut stopped = false;
        for (index, observation) in observations.iter().enumerate() {
            if checkpoint.is_some_and(|cp| !cp.should_continue()) {
                stopped = true;
                break;
            }
            // WQ-12 T1.2: a harness digest is not distilled as a single
            // memory — it goes through the multi-candidate extractor, which
            // produces zero or more typed memories with evidence.
            if observation.capture == "session_delta" {
                let Some(memory_service) = &memory_service else {
                    tracing::warn!(
                        "ConsolidateLoop: session extraction skipped for {}: no memory service",
                        observation.id
                    );
                    if let Some(cp) = checkpoint {
                        cp.item_done(&observation.id, "error", observations.len());
                    }
                    continue;
                };
                match self
                    .extract_session_observation(
                        db,
                        memory_service,
                        project_name,
                        observation,
                        similarity_min,
                    )
                    .await
                {
                    Ok(report) => {
                        tracing::info!(
                            "SessionExtract: {} memories, {} noise, {} dropped from {}",
                            report.memories,
                            report.noise,
                            report.dropped,
                            observation.id
                        );
                        if let Some(cp) = checkpoint {
                            cp.item_done(&observation.id, "ok", observations.len());
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            "ConsolidateLoop: session extraction failed for {}: {e}",
                            observation.id
                        );
                        if let Some(cp) = checkpoint {
                            cp.item_done(&observation.id, "error", observations.len());
                        }
                    }
                }
                continue;
            }
            let duplicates = match self
                .find_duplicate_memories(db, project_name, observation, 3, similarity_min)
                .await
            {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(
                        "ConsolidateLoop: duplicate lookup failed for {}: {e}",
                        observation.id
                    );
                    Vec::new()
                }
            };
            // C9 deterministic pre-match: when the normalized observation
            // title equals a candidate's, merge directly without an AI call
            // (same persist flow as an LLM merge).
            let (decision, used_llm) = match deterministic_title_match(observation, &duplicates) {
                Some(decision) => {
                    tracing::info!(
                        "ConsolidateLoop: deterministic duplicate match for {} -> {}",
                        observation.id,
                        decision.merge_with
                    );
                    (decision, false)
                }
                None => match self.distill_observation(observation, &duplicates).await {
                    Ok(d) => (d, true),
                    Err(e) => {
                        tracing::warn!(
                            "ConsolidateLoop: distillation failed for {}: {e}",
                            observation.id
                        );
                        if let Some(cp) = checkpoint {
                            cp.item_done(&observation.id, "error", observations.len());
                        }
                        continue;
                    }
                },
            };
            // D11 shadow mode: measure what the bounded decision would have
            // said next to the generative verdict. Behavior never changes
            // while shadow is on; the deterministic pre-match stays
            // zero-AI by construction (C9), so it is not shadowed.
            if used_llm && self.decide_shadow && !shadow_skipped {
                match self
                    .shadow_decide(observation, &duplicates, &decision)
                    .await
                {
                    Ok(shadow) => {
                        tracing::info!(
                            target: "decide_shadow",
                            observation = %shadow.observation_id,
                            rubric = %shadow.rubric,
                            decision_llm = %shadow.decision_llm,
                            best = %shadow.best,
                            probs = ?shadow.probs,
                            confidence = shadow.confidence,
                            agreement = shadow.agreement,
                            "decide_shadow"
                        );
                    }
                    Err(e) => {
                        shadow_skipped = true;
                        tracing::warn!(
                            "ConsolidateLoop: decide shadow disabled for this pass: {e}"
                        );
                    }
                }
            }
            if decision.action == "noise" {
                if let Err(e) = self.decay_noise(db, observation).await {
                    tracing::warn!(
                        "ConsolidateLoop: noise decay failed for {}: {e}",
                        observation.id
                    );
                }
                if let Some(cp) = checkpoint {
                    cp.item_done(&observation.id, "noise", observations.len());
                }
                continue;
            }
            let Some(memory_service) = &memory_service else {
                tracing::warn!(
                    "ConsolidateLoop: persistence failed for {}: no memory service",
                    observation.id
                );
                continue;
            };
            if let Err(e) = self
                .persist_consolidation(db, memory_service, project_name, observation, &decision)
                .await
            {
                tracing::warn!(
                    "ConsolidateLoop: persistence failed for {}: {e}",
                    observation.id
                );
                if let Some(cp) = checkpoint {
                    cp.item_done(&observation.id, "error", observations.len());
                }
                continue;
            }
            tracing::info!(
                "ConsolidateLoop: processed {}/{} observation {} as {}",
                index + 1,
                observations.len(),
                observation.id,
                decision.kind
            );
            if let Some(cp) = checkpoint {
                cp.item_done(&observation.id, "ok", observations.len());
            }
        }

        // C8 step 5: derived-observation reconcile + synthesis, in the same
        // pass (opt-in via `ai.observations.enabled`; default off). A failure
        // never fails the consolidation — the deterministic lifecycle keeps
        // staleness correct without the LLM stage.
        if !stopped && self.observations.enabled {
            match self.observations_pass(project_name, checkpoint).await {
                Ok(report) => tracing::info!(
                    "ObservationsPass: {} scope(s), {} summarized, {} fallback, {} embedding retry, {} deferred, {} failed",
                    report.scopes,
                    report.summarized,
                    report.fallbacks,
                    report.embedding_retries,
                    report.deferred,
                    report.failed
                ),
                Err(err) => tracing::warn!("ObservationsPass for {project_name}: {err}"),
            }
        }
        Ok(())
    }

    /// `MemoryConsolidate: the MCP-design name for the reusable loop.
    pub async fn memory_consolidate(
        &self,
        project_name: &str,
        max_items: usize,
    ) -> Result<(), String> {
        self.consolidate_loop(project_name, max_items, None).await
    }

    /// WQ-12 T0.4: the bounded one-shot entry point used by the plugin child
    /// fallback when no daemon owns the continuous loop.
    ///
    /// The window is clamped to `1..=MAX_ONE_SHOT_ITEMS` regardless of the
    /// caller's request, so a client surface can never turn a fallback into a
    /// backlog sweep. Pass semantics (session extraction, dedupe, noise decay,
    /// observations) are exactly [`Optimizer::consolidate_loop`]'s.
    pub async fn consolidate_one_shot(
        &self,
        project_name: &str,
        max_items: usize,
        checkpoint: Option<&dyn PassCheckpoint>,
    ) -> Result<(), String> {
        let bounded = max_items.clamp(1, MAX_ONE_SHOT_ITEMS);
        self.consolidate_loop(project_name, bounded, checkpoint)
            .await
    }

    /// Projects that still hold `current` observations (F4 §B.5: the
    /// daemon-owned loop discovers its work in the store, so team clients
    /// can capture for repos unknown to the server config). One pass per
    /// project keeps `consolidate_loop`'s per-project filter intact.
    ///
    /// C8 §4.9: two discovery branches, deduplicated in Rust — the raw
    /// backlog (non-derived `current` observations) plus the derived backlog
    /// (stale observations, fallback summaries pending an upgrade, rows
    /// without an embedding). Without the second branch a project whose only
    /// work is derived observations would never run the pass.
    ///
    /// The derived branch is bounded to `kind = 'observation'` and
    /// `status IN ['current', 'stale']`: archived/superseded derived rows
    /// (which can still carry `generated_by = 'fallback'` or no embedding)
    /// must not keep their project selected forever.
    pub async fn pending_observation_projects(&self) -> Result<Vec<String>, String> {
        let db = self.db.as_ref().ok_or("database not connected")?;
        let raw_query = "SELECT project FROM memory WHERE kind = 'observation' AND status = 'current' AND (store = NONE OR store != 'derived') GROUP BY project;";
        let derived_query = "SELECT project FROM memory WHERE kind = 'observation' AND store = 'derived' AND status IN ['current', 'stale'] AND (status = 'stale' OR details.generated_by = 'fallback' OR embedding = NONE) GROUP BY project;";
        let mut projects: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for query in [raw_query, derived_query] {
            let outcome = db
                .execute(query)
                .await
                .map_err(|e| format!("select observation projects: {e}"))?;
            let rows = ibis_db::value::decode_row_list::<ProjectRow>(
                outcome.first().unwrap_or(&Value::None),
                query,
            )
            .map_err(|e| format!("decode observation projects: {e}"))?;
            for row in rows {
                let Some(rid) = row.project else { continue };
                // WQ-13 B6: carry the **record id** through; the loop uses it
                // verbatim. Stripping `repo:` and re-deriving it would lose
                // the ULID case and is exactly the legacy bypass B6 removes.
                let plain = ibis_db::ids::record_id_to_plain(&rid);
                // Only the `repo` table carries a memory project; a foreign
                // record id is not an identity and is skipped.
                if plain.starts_with("repo:") && seen.insert(plain.clone()) {
                    projects.push(plain);
                }
            }
        }
        Ok(projects)
    }

    async fn select_observations(
        &self,
        db: &Arc<dyn Executor>,
        project_name: &str,
        max_items: usize,
    ) -> Result<Vec<ConsolidationObservation>, String> {
        // C8 §4.9: derived observations (the observation engine's rows) are
        // NOT raw distillation input — without this exclusion the
        // consolidation would distill its own artifacts and the daemon would
        // treat them as perpetual backlog.
        let mut where_parts = vec![
            "kind = 'observation'",
            "status = 'current'",
            "(store = NONE OR store != 'derived')",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        if let Some(predicate) = project_filter_sql(project_name) {
            where_parts.push(predicate);
        }
        let query = format!(
            "SELECT id, title, content, embedding, confidence, owner, visibility, details.capture AS capture, details.capture_hash AS capture_hash, provenance.session AS session, IF details.capture_priority = 'fast' THEN 0 ELSE 1 END AS capture_rank FROM memory WHERE {} ORDER BY capture_rank ASC, created_at ASC LIMIT {max_items};",
            where_parts.join(" AND ")
        );
        let outcome = db
            .execute(&query)
            .await
            .map_err(|e| format!("select observations: {e}"))?;
        let rows = ibis_db::value::decode_row_list::<ObservationRow>(
            outcome.first().unwrap_or(&Value::None),
            &query,
        )
        .map_err(|e| format!("parse observations: {e}"))?;
        let mut observations = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row
                .id
                .as_ref()
                .map(ibis_db::ids::record_id_to_plain)
                .unwrap_or_default();
            let content = row.content.unwrap_or_default();
            if !ibis_db::ids::is_safe_record_id(&id) || content.trim().is_empty() {
                continue;
            }
            observations.push(ConsolidationObservation {
                id,
                title: row.title.unwrap_or_default(),
                content,
                embedding: row.embedding,
                confidence: row.confidence.map(|c| c.get()).unwrap_or(0.5),
                owner: row.owner.unwrap_or_default(),
                visibility: row.visibility.unwrap_or_default(),
                capture: row.capture.unwrap_or_default(),
                capture_hash: row.capture_hash.unwrap_or_default(),
                session: row.session.unwrap_or_default(),
            });
        }
        Ok(observations)
    }

    async fn find_duplicate_memories(
        &self,
        db: &Arc<dyn Executor>,
        project_name: &str,
        observation: &ConsolidationObservation,
        limit: usize,
        similarity_min: f64,
    ) -> Result<Vec<DuplicateMemory>, String> {
        let limit = limit.clamp(1, 8);
        let Some(embedding) = &observation.embedding else {
            return Ok(Vec::new());
        };
        // Match candidate visibility to the observation so personal content
        // never enters a team distill prompt (the team `local:M` hint can
        // still fall back to cloud). Owner binds (F-002) — user-controlled
        // value.
        let owner = observation.owner.trim();
        let (visibility_clause, bindings): (String, ibis_db::executor::Vars) = if observation
            .visibility
            .trim()
            .eq_ignore_ascii_case("personal")
        {
            if owner.is_empty() {
                return Ok(Vec::new());
            }
            let mut vars = ibis_db::executor::Vars::new();
            vars.insert("dup_owner".into(), Value::from_t(owner));
            (
                "visibility = 'personal' AND owner = $dup_owner".to_string(),
                vars,
            )
        } else {
            ("visibility = 'team'".to_string(), Default::default())
        };
        let mut where_parts = vec![
            "kind != 'observation'".to_string(),
            "status = 'current'".to_string(),
            // Rows created before their embedding is computed (or embedded
            // later by the batch worker) are not candidates; a NONE column
            // makes the cosine function fail for the whole query.
            "embedding != NONE".to_string(),
            visibility_clause,
        ];
        if let Some(predicate) = project_filter_sql(project_name) {
            where_parts.push(predicate);
        }
        let query = format!(
            "SELECT id, kind, title, content, visibility, owner, vector::similarity::cosine(embedding, $obs_embedding) AS score FROM memory WHERE {} ORDER BY vector::distance::cosine(embedding, $obs_embedding) LIMIT {limit};",
            where_parts.join(" AND ")
        );
        let mut vars = bindings;
        vars.insert("obs_embedding".into(), embedding.clone().into_value());
        let outcome = db
            .smart_query(&query, vars)
            .await
            .map_err(|e| e.to_string())?;
        let rows = ibis_db::value::decode_row_list::<DuplicateRow>(
            outcome.first().unwrap_or(&Value::None),
            &query,
        )
        .map_err(|e| format!("unexpected duplicate result type: {e}"))?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row
                .id
                .as_ref()
                .map(ibis_db::ids::record_id_to_plain)
                .unwrap_or_default();
            if !ibis_db::ids::is_safe_record_id(&id) {
                continue;
            }
            result.push(DuplicateMemory {
                id,
                kind: row.kind.unwrap_or_default(),
                title: row.title.unwrap_or_default(),
                content: row.content.unwrap_or_default(),
                score: row.score.map(|s| s.get()).unwrap_or(0.0),
            });
        }
        // C9/F6: the top-3 window is similarity-filtered — rows below the
        // pass floor (including embedding-less rows, which score 0.0) never
        // reach the distillation prompt. The floor is the explicit per-pass
        // override when present, otherwise `self.dup_similarity_min`.
        let min = similarity_min.clamp(0.0, 1.0);
        result.retain(|duplicate| duplicate.score >= min);
        Ok(result)
    }

    async fn distill_observation(
        &self,
        observation: &ConsolidationObservation,
        duplicates: &[DuplicateMemory],
    ) -> Result<ConsolidationDecision, String> {
        let ai = self
            .ai
            .as_ref()
            .ok_or_else(|| "AI provider not configured".to_string())?;
        let candidates = serde_json::to_string(duplicates).unwrap_or_else(|_| "[]".to_string());
        let prompt = build_distill_prompt(&observation.content, &candidates);
        // Personal observation content must not leave the machine via cloud
        // fallback.
        let route_hint = if observation
            .visibility
            .trim()
            .eq_ignore_ascii_case("personal")
        {
            CONSOLIDATION_PERSONAL_ROUTE_HINT
        } else {
            CONSOLIDATION_ROUTE_HINT
        };
        let contents = [ibis_ai::Content {
            role: "user".to_string(),
            parts: vec![ibis_ai::Part { text: prompt }],
        }];
        // C7 strict mode retries the distillation ONCE when the per-kind
        // required details keys are missing; warn mode keeps the partial
        // details with a log line. Every attempt is billed.
        let mut strict_retried = false;
        loop {
            let response = ai
                .generate_content(
                    &contents,
                    GenerationConfig {
                        route_hint: route_hint.to_string(),
                        temperature: 0.1,
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| e.to_string())?;
            if let Some(usage) = &response.usage_metadata {
                if let Some(db) = &self.db {
                    let tracker = ibis_ai::CostTracker::new(Some(
                        Arc::new(DbCostStore(db.clone())) as Arc<dyn ibis_ai::CostStore>,
                    ));
                    // WQ-8 R1: per-endpoint pricing; `None` = blended rate.
                    tracker
                        .record_usage_with_hint(
                            "system:memory_consolidation",
                            usage.prompt_token_count.max(0) as u64,
                            usage.candidates_token_count.max(0) as u64,
                            usage.cached_tokens(),
                            ai.reasoning_cost_hint().as_ref(),
                        )
                        .await;
                }
            }
            let text: String = response
                .content
                .parts
                .iter()
                .map(|p| p.text.as_str())
                .collect();
            let decision = parse_consolidation_decision(&text)?;
            if decision.action == "merge"
                && !contains_duplicate_id(duplicates, &decision.merge_with)
            {
                return Err(format!(
                    "merge target {:?} was not a supplied candidate",
                    decision.merge_with
                ));
            }
            // Missing `details` counts as an empty object here: the
            // distillation prompt asks for the rubric keys, so strict mode
            // must not silently accept their absence (the add-path stays
            // backward compatible because its `details` param is optional).
            let effective_details = if decision.details.is_null() {
                serde_json::json!({})
            } else {
                decision.details.clone()
            };
            if let Err(msg) = ibis_search::memory::details::validate_memory_details(
                &decision.kind,
                &effective_details,
            ) {
                match self.schema_enforcement {
                    ibis_search::memory::details::SchemaEnforcement::Strict => {
                        if strict_retried {
                            return Err(format!("distill details: {msg}"));
                        }
                        strict_retried = true;
                        continue;
                    }
                    ibis_search::memory::details::SchemaEnforcement::Warn => {
                        tracing::warn!("distill details: {msg}");
                    }
                }
            }
            return Ok(decision);
        }
    }

    /// D11 shadow mode: computes the bounded `is_noise` decision over the
    /// observation and its duplicate window. The measurement is local-only
    /// (`local_only:S`) for team and personal content alike: it calibrates
    /// the tier-S model, so a cloud fallback would measure the wrong model. A
    /// missing tier-S model fails here and the caller logs it once.
    async fn shadow_decide(
        &self,
        observation: &ConsolidationObservation,
        duplicates: &[DuplicateMemory],
        decision: &ConsolidationDecision,
    ) -> Result<DecideShadow, String> {
        let ai = self
            .ai
            .as_ref()
            .ok_or_else(|| "AI provider not configured".to_string())?;
        let state = build_is_noise_state(&observation.content, duplicates);
        let result = decide_with_hint(
            &state,
            &[is_noise_question()],
            ai.as_ref(),
            DECIDE_SHADOW_ROUTE_HINT,
        )
        .await
        .map_err(|e| format!("decide({IS_NOISE_QUESTION_ID}): {e}"))?;
        if let Some(usage) = &result.usage {
            if let Some(db) = &self.db {
                let tracker = ibis_ai::CostTracker::new(Some(
                    Arc::new(DbCostStore(db.clone())) as Arc<dyn ibis_ai::CostStore>
                ));
                // WQ-8 R1: per-endpoint pricing; `None` = blended rate.
                tracker
                    .record_usage_with_hint(
                        "system:decide_shadow",
                        usage.prompt_token_count.max(0) as u64,
                        usage.candidates_token_count.max(0) as u64,
                        usage.cached_tokens(),
                        ai.reasoning_cost_hint().as_ref(),
                    )
                    .await;
            }
        }
        let answer = result.answers.get(IS_NOISE_QUESTION_ID).ok_or_else(|| {
            format!("decide({IS_NOISE_QUESTION_ID}): answer missing from the result")
        })?;
        Ok(decide_shadow_record(&observation.id, decision, answer))
    }

    /// WQ-12 T1.2: extracts zero or more typed memories from one session
    /// digest. The candidate window is the top `MAX_SESSION_MEMORIES` typed
    /// memories; `merge`/`supersede` targets must be in that window, so the
    /// model can never invent an id. A successful pass archives the digest,
    /// including when the model classified it as noise.
    async fn extract_session_observation(
        &self,
        db: &Arc<dyn Executor>,
        service: &SearchService,
        project_name: &str,
        observation: &ConsolidationObservation,
        similarity_min: f64,
    ) -> Result<SessionExtractReport, String> {
        let ai = self
            .ai
            .as_ref()
            .ok_or_else(|| "AI provider not configured".to_string())?;
        let duplicates = self
            .find_duplicate_memories(
                db,
                project_name,
                observation,
                MAX_SESSION_MEMORIES,
                similarity_min,
            )
            .await?;
        let candidates: Vec<SessionCandidate> = duplicates
            .iter()
            .map(|duplicate| SessionCandidate {
                id: duplicate.id.clone(),
                kind: duplicate.kind.clone(),
                title: duplicate.title.clone(),
                content: duplicate.content.clone(),
                score: duplicate.score,
            })
            .collect();
        let candidate_ids: Vec<String> = candidates
            .iter()
            .map(|candidate| candidate.id.clone())
            .collect();
        let candidates_json =
            serde_json::to_string(&candidates).unwrap_or_else(|_| "[]".to_string());
        let prompt = build_session_extract_prompt(&observation.content, &candidates_json);
        let route_hint = if observation
            .visibility
            .trim()
            .eq_ignore_ascii_case("personal")
        {
            CONSOLIDATION_PERSONAL_ROUTE_HINT
        } else {
            CONSOLIDATION_ROUTE_HINT
        };
        let contents = [ibis_ai::Content {
            role: "user".to_string(),
            parts: vec![ibis_ai::Part { text: prompt }],
        }];
        let response = ai
            .generate_content(
                &contents,
                GenerationConfig {
                    route_hint: route_hint.to_string(),
                    temperature: 0.1,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        if let Some(usage) = &response.usage_metadata {
            if let Some(db) = &self.db {
                let tracker = ibis_ai::CostTracker::new(Some(
                    Arc::new(DbCostStore(db.clone())) as Arc<dyn ibis_ai::CostStore>
                ));
                tracker
                    .record_usage_with_hint(
                        "system:memory_session_extract",
                        usage.prompt_token_count.max(0) as u64,
                        usage.candidates_token_count.max(0) as u64,
                        usage.cached_tokens(),
                        ai.reasoning_cost_hint().as_ref(),
                    )
                    .await;
            }
        }
        let text: String = response
            .content
            .parts
            .iter()
            .map(|part| part.text.as_str())
            .collect();
        let extracted = parse_session_extract_response(&text)?;
        let explicit_intent = digest_has_explicit_intent(&observation.content);

        let mut report = SessionExtractReport::default();
        let mut pending: Vec<ExtractedMemory> = Vec::new();
        for mut memory in extracted {
            match validate_extracted_memory(&memory, &candidate_ids) {
                Ok(validation) => {
                    if memory.action == "noise" {
                        report.noise += 1;
                        continue;
                    }
                    if validation.has_warnings() {
                        tracing::warn!(
                            "SessionExtract: {} ({}): {}",
                            observation.id,
                            memory.kind,
                            validation.warnings.join("; ")
                        );
                    }
                    redact_extracted_memory(&mut memory);
                    pending.push(memory);
                }
                Err(err) => {
                    report.dropped += 1;
                    tracing::warn!("SessionExtract: dropped candidate: {err}");
                }
            }
        }

        let (workspace_root, anchor_mode) = match &self.workspace {
            Some(resolve) => resolve(project_name),
            None => (String::new(), String::new()),
        };
        let visibility = if observation
            .visibility
            .trim()
            .eq_ignore_ascii_case("personal")
        {
            "personal".to_string()
        } else {
            "team".to_string()
        };
        let had_candidates = !pending.is_empty();
        for memory in pending {
            let mut details = memory.details.clone();
            if let Some(object) = details.as_object_mut() {
                // C7 `details` arrays may hold only scalars, so the structured
                // evidence lives in `evidence_json` and the filterable form is
                // one stable string per item (`kind:ref — excerpt`).
                let evidence_lines: Vec<String> = memory
                    .evidence
                    .iter()
                    .map(|evidence| {
                        let mut line = format!("{}:{}", evidence.kind, evidence.reference);
                        if !evidence.excerpt.is_empty() {
                            line.push_str(" — ");
                            line.push_str(&evidence.excerpt);
                        }
                        line
                    })
                    .collect();
                object.insert("evidence".to_string(), serde_json::json!(evidence_lines));
                object.insert(
                    "evidence_json".to_string(),
                    serde_json::json!(serde_json::to_string(&memory.evidence)
                        .unwrap_or_else(|_| "[]".to_string())),
                );
                object.insert(
                    "review".to_string(),
                    serde_json::json!(review_state_with_context(&memory, explicit_intent)),
                );
                object.insert(
                    "extracted_from".to_string(),
                    serde_json::json!(observation.id),
                );
                if !observation.capture_hash.is_empty() {
                    object.insert(
                        "capture_hash".to_string(),
                        serde_json::json!(observation.capture_hash),
                    );
                }
            }
            let supersedes = match memory.action.as_str() {
                "merge" => memory.merge_with.clone(),
                "supersede" => memory.supersedes.clone(),
                _ => String::new(),
            };
            let mut params = ibis_search::memory::add::AddMemoryParams {
                project_name: project_name.to_string(),
                kind: memory.kind.clone(),
                title: memory.title.clone(),
                content: memory.content.clone(),
                status: "current".to_string(),
                confidence: Some(memory.confidence),
                visibility: visibility.clone(),
                owner: observation.owner.clone(),
                valid_until: memory.valid_until.clone(),
                provenance_agent: "agent".to_string(),
                provenance_session: observation.session.clone(),
                provenance_tool: "extract_session_delta".to_string(),
                supersedes,
                derived_from: vec![observation.id.clone()],
                workspace_root: workspace_root.clone(),
                anchor_mode: anchor_mode.clone(),
                details: Some(details),
                dynamics: true,
                ..Default::default()
            };
            match service
                .add_memory(&ibis_search::ActorContext::LOCAL, &mut params)
                .await
            {
                Ok(_) => report.memories += 1,
                Err(err) => {
                    report.dropped += 1;
                    tracing::warn!(
                        "SessionExtract: write failed for {} ({}): {err}",
                        observation.id,
                        memory.kind
                    );
                }
            }
        }

        if had_candidates && report.memories == 0 {
            return Err(format!(
                "all {} session candidate(s) failed to persist; digest kept for retry",
                report.dropped
            ));
        }
        self.archive_session_digest(db, observation).await?;
        report.archived = true;
        Ok(report)
    }

    async fn archive_session_digest(
        &self,
        db: &Arc<dyn Executor>,
        observation: &ConsolidationObservation,
    ) -> Result<(), String> {
        if !ibis_db::ids::is_safe_record_id(&observation.id) {
            return Err(format!("unsafe session digest id {:?}", observation.id));
        }
        let query = format!(
            "UPDATE {} SET status = 'archived', valid_until = time::now(), updated_at = time::now();",
            observation.id
        );
        db.execute(&query)
            .await
            .map_err(|e| format!("archive session digest: {e}"))?;
        Ok(())
    }

    async fn persist_consolidation(
        &self,
        db: &Arc<dyn Executor>,
        service: &SearchService,
        project_name: &str,
        observation: &ConsolidationObservation,
        decision: &ConsolidationDecision,
    ) -> Result<(), String> {
        let supersedes = if decision.action == "merge" {
            decision.merge_with.trim().to_string()
        } else {
            observation.id.clone()
        };
        let confidence = decision.confidence;
        let mut visibility = observation.visibility.clone();
        if visibility != "personal" {
            visibility = "team".to_string();
        }
        let (workspace_root, anchor_mode) = match &self.workspace {
            Some(resolve) => resolve(project_name),
            None => (String::new(), String::new()),
        };
        let mut params = ibis_search::memory::add::AddMemoryParams {
            project_name: project_name.to_string(),
            kind: decision.kind.clone(),
            title: decision.title.clone(),
            content: decision.content.clone(),
            status: "current".to_string(),
            confidence: Some(confidence),
            visibility,
            owner: observation.owner.clone(),
            valid_until: decision.valid_until.clone(),
            provenance_tool: "memory_consolidate".to_string(),
            supersedes,
            workspace_root,
            anchor_mode,
            details: if decision.details.is_null() {
                None
            } else {
                Some(decision.details.clone())
            },
            ..Default::default()
        };
        let actor = ibis_search::ActorContext::LOCAL;
        let new_id = service
            .add_memory(&actor, &mut params)
            .await
            .map_err(|e| e.to_string())?;

        let valid_until = if decision.valid_until.trim().is_empty() {
            "time::now()".to_string()
        } else {
            format!(
                "d'{}'",
                ibis_db::ids::escape_sql(decision.valid_until.trim())
            )
        };
        let observation_id = observation.id.clone();
        let mut query = String::from("BEGIN TRANSACTION;\n");
        if decision.action == "merge" && ibis_db::ids::is_safe_record_id(&observation_id) {
            // D17 R4: both endpoints are persisted (new memory + selected
            // observation) before the RELATE.
            query.push_str(&format!("RELATE {new_id}->supersedes->{observation_id};\n"));
        }
        query.push_str(&format!(
            "UPDATE {observation_id} SET status = 'archived', valid_until = {valid_until}, updated_at = time::now();\n"
        ));
        query.push_str("COMMIT TRANSACTION;");
        db.execute(&query)
            .await
            .map_err(|e| format!("archive source observation: {e}"))?;
        Ok(())
    }

    /// WQ-9 T2.5: executes one queued `memory_reflect` task.
    ///
    /// The task is already claimed by the E16 runner (lease/fencing), so this
    /// method only performs the reflection: load the cluster, skip a duplicate
    /// reflection inside the cooldown window, build the D13 prompt, call the
    /// tier-M model, and persist a `reasoning` memory (or verify/update the
    /// top-down invariant). A missing cluster or an empty candidate window is
    /// a completed no-op, never a task failure.
    pub async fn reflect_cluster(
        &self,
        project_name: &str,
        cluster_id: &str,
        invariant_id: Option<&str>,
        momentum_hint: Option<f64>,
    ) -> Result<(), String> {
        let db = self.db.as_ref().ok_or("database not connected")?;
        let ai = self.ai.as_ref().ok_or("AI provider not configured")?;
        if !ibis_db::ids::is_safe_record_id(cluster_id) {
            return Err(format!("unsafe reflection cluster id {cluster_id:?}"));
        }
        let dim = self.embedding_dimensions;
        let Some(state) =
            ibis_search::memory::dynamics::repo::load_cluster(db.as_ref(), cluster_id, dim)
                .await
                .map_err(|e| format!("load reflection cluster: {e}"))?
        else {
            tracing::info!(
                target: "memory_reflect",
                cluster = %cluster_id,
                "memory_reflect_cluster_missing"
            );
            return Ok(());
        };
        if state.anchor_kind.as_deref() != Some("memory") {
            tracing::info!(
                target: "memory_reflect",
                cluster = %cluster_id,
                anchor_kind = %state.anchor_kind.as_deref().unwrap_or(""),
                "memory_reflect_unsupported_anchor"
            );
            return Ok(());
        }
        let cluster = parse_reflection_cluster(&state, project_name, momentum_hint)?;

        if reflection_exists(db, &cluster).await? {
            tracing::info!(
                target: "memory_reflect",
                cluster = %cluster_id,
                "memory_reflect_idempotent_skip"
            );
            return Ok(());
        }

        let candidates = self.select_reflection_candidates(db, &cluster).await?;
        if candidates.is_empty() {
            tracing::info!(
                target: "memory_reflect",
                cluster = %cluster_id,
                "memory_reflect_no_candidates"
            );
            touch_reflection_cooldown(db, cluster_id).await;
            return Ok(());
        }
        let invariant = load_reflection_invariant(db, invariant_id).await?;
        let candidates_json = serde_json::to_string(
            &candidates
                .iter()
                .map(|candidate| DuplicateMemory {
                    id: candidate.id.clone(),
                    kind: candidate.kind.clone(),
                    title: candidate.title.clone(),
                    content: candidate.content.clone(),
                    score: 0.0,
                })
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|_| "[]".to_string());
        let prompt =
            build_reflection_prompt(&cluster, &candidates, invariant.as_ref(), &candidates_json);

        let route_hint = if cluster.scope.starts_with("personal") {
            CONSOLIDATION_PERSONAL_ROUTE_HINT
        } else {
            CONSOLIDATION_ROUTE_HINT
        };
        let contents = [ibis_ai::Content {
            role: "user".to_string(),
            parts: vec![ibis_ai::Part { text: prompt }],
        }];
        let response = ai
            .generate_content(
                &contents,
                GenerationConfig {
                    route_hint: route_hint.to_string(),
                    temperature: 0.1,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| format!("reflection generate: {e}"))?;
        if let Some(usage) = &response.usage_metadata {
            let tracker = ibis_ai::CostTracker::new(Some(
                Arc::new(DbCostStore(db.clone())) as Arc<dyn ibis_ai::CostStore>
            ));
            tracker
                .record_usage_with_hint(
                    "system:memory_reflection",
                    usage.prompt_token_count.max(0) as u64,
                    usage.candidates_token_count.max(0) as u64,
                    usage.cached_tokens(),
                    ai.reasoning_cost_hint().as_ref(),
                )
                .await;
        }
        let text: String = response
            .content
            .parts
            .iter()
            .map(|part| part.text.as_str())
            .collect();
        let mut decision = parse_consolidation_decision(&text)?;
        decision.invariant_status = normalize_invariant_status(&decision.invariant_status);
        if decision.action == "merge" && !candidates.iter().any(|c| c.id == decision.merge_with) {
            return Err(format!(
                "reflection merge target {:?} was not a supplied candidate",
                decision.merge_with
            ));
        }

        self.persist_reflection(
            db,
            project_name,
            &cluster,
            &candidates,
            invariant.as_ref(),
            &decision,
        )
        .await?;
        touch_reflection_cooldown(db, cluster_id).await;
        Ok(())
    }

    /// Loads the bounded memory window the reflection prompt sees.
    async fn select_reflection_candidates(
        &self,
        db: &Arc<dyn Executor>,
        cluster: &ReflectionCluster,
    ) -> Result<Vec<ReflectionCandidate>, String> {
        // WQ-13 B6: the cluster row carries the assigned repo id; the key's
        // readable project part is not an identity.
        let Some(repo_id) = ibis_db::ids::canonical_repo_ref(&cluster.repo_id) else {
            return Err(format!(
                "reflection cluster {} has no assigned repo id",
                cluster.cluster_id
            ));
        };
        let mut vars = ibis_db::executor::Vars::new();
        vars.insert(
            "kind".into(),
            ibis_db::value::Value::from_t(cluster.kind.as_str()),
        );
        let owner = cluster
            .scope
            .strip_prefix("personal:")
            .unwrap_or_default()
            .to_string();
        vars.insert(
            "owner".into(),
            ibis_db::value::Value::from_t(owner.as_str()),
        );
        let sql = format!(
            "SELECT id, kind, title, content, provenance.source_path AS source_path, \
             provenance.session AS session FROM memory \
             WHERE project = {repo_id} AND status = 'current' AND kind = $kind \
               AND (store = NONE OR store != 'derived') \
               AND (visibility = 'team' OR (visibility = 'personal' AND owner = $owner)) \
             ORDER BY created_at DESC LIMIT 24;"
        );
        let outcome = db
            .smart_query(&sql, vars)
            .await
            .map_err(|e| format!("select reflection memories: {e}"))?;
        let rows = outcome
            .rows::<ReflectionMemoryRow>(&sql)
            .map_err(|e| format!("decode reflection memories: {e}"))?;
        let mut candidates: Vec<ReflectionCandidate> = rows
            .into_iter()
            .filter_map(|row| {
                let id = row.id.map(|id| ibis_db::ids::record_id_to_plain(&id))?;
                let content = row.content.unwrap_or_default();
                if !ibis_db::ids::is_safe_record_id(&id) || content.trim().is_empty() {
                    return None;
                }
                Some(ReflectionCandidate {
                    id,
                    kind: row.kind.unwrap_or_default(),
                    title: row.title.unwrap_or_default(),
                    content,
                    source_path: row.source_path.unwrap_or_default(),
                    session: row.session.unwrap_or_default(),
                })
            })
            .collect();
        if cluster.anchor != cluster.kind && !cluster.anchor.is_empty() {
            if let Some(filtered) = filter_reflection_anchor(db, cluster, &candidates).await? {
                candidates = filtered;
            }
        }
        candidates.truncate(8);
        Ok(candidates)
    }

    /// Persists the reflection verdict. `noise`/`holds` are a completed no-op;
    /// `obsolete` supersedes the invariant once; a normal verdict writes a
    /// `reasoning` memory with the cluster provenance in `details`.
    #[allow(clippy::too_many_arguments)]
    async fn persist_reflection(
        &self,
        _db: &Arc<dyn Executor>,
        project_name: &str,
        cluster: &ReflectionCluster,
        candidates: &[ReflectionCandidate],
        invariant: Option<&ReflectionInvariant>,
        decision: &ConsolidationDecision,
    ) -> Result<(), String> {
        let action = decision.action.as_str();
        let obsolete = decision.invariant_status == "obsolete";
        if action == "noise" || (action != "merge" && decision.invariant_status == "holds") {
            tracing::info!(
                target: "memory_reflect",
                cluster = %cluster.cluster_id,
                action = %action,
                invariant_status = %decision.invariant_status,
                "memory_reflect_no_write"
            );
            return Ok(());
        }
        if decision.content.trim().is_empty() && !obsolete {
            return Err("reflection content is empty".to_string());
        }
        let service = match &self.search {
            Some(service) => service.clone(),
            None => Arc::new(SearchService::new(self.db.clone(), self.ai.clone())),
        };
        let kind = if decision.kind.trim().is_empty() {
            "reasoning".to_string()
        } else {
            decision.kind.clone()
        };
        let title = if decision.title.trim().is_empty() {
            format!("Reflection: {}", cluster.anchor_key)
        } else {
            decision.title.clone()
        };
        let supersedes = if action == "merge" {
            decision.merge_with.clone()
        } else if obsolete {
            invariant
                .map(|invariant| invariant.id.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let mut details = if decision.details.is_null() {
            serde_json::json!({})
        } else {
            decision.details.clone()
        };
        if let Some(object) = details.as_object_mut() {
            object.insert(
                "cluster_id".to_string(),
                serde_json::Value::String(cluster.cluster_id.clone()),
            );
            object.insert(
                "surprise".to_string(),
                serde_json::json!(cluster.surprise_mean),
            );
            object.insert(
                "momentum".to_string(),
                serde_json::json!(cluster.momentum_acc),
            );
            if let Some(invariant) = invariant {
                object.insert(
                    "invariant_id".to_string(),
                    serde_json::Value::String(invariant.id.clone()),
                );
            }
            if !decision.invariant_status.is_empty() {
                object.insert(
                    "invariant_status".to_string(),
                    serde_json::Value::String(decision.invariant_status.clone()),
                );
            }
        }
        let visibility = if cluster.scope.starts_with("personal") {
            "personal".to_string()
        } else {
            "team".to_string()
        };
        let owner = cluster
            .scope
            .strip_prefix("personal:")
            .unwrap_or_default()
            .to_string();
        let (workspace_root, anchor_mode) = match &self.workspace {
            Some(resolve) => resolve(project_name),
            None => (String::new(), String::new()),
        };
        let mut params = ibis_search::memory::add::AddMemoryParams {
            project_name: project_name.to_string(),
            kind,
            title,
            content: decision.content.clone(),
            status: "current".to_string(),
            confidence: Some(if decision.confidence > 0.0 {
                decision.confidence
            } else {
                0.6
            }),
            visibility,
            owner,
            provenance_tool: "memory_reflect".to_string(),
            supersedes,
            workspace_root,
            anchor_mode,
            details: Some(details),
            ..Default::default()
        };
        let actor = ibis_search::ActorContext::LOCAL;
        let new_id = service
            .add_memory(&actor, &mut params)
            .await
            .map_err(|e| format!("persist reflection: {e}"))?;
        tracing::info!(
            target: "memory_reflect",
            cluster = %cluster.cluster_id,
            memory = %new_id,
            action = %action,
            invariant_status = %decision.invariant_status,
            candidates = candidates.len(),
            "memory_reflect_written"
        );
        Ok(())
    }

    async fn decay_noise(
        &self,
        db: &Arc<dyn Executor>,
        observation: &ConsolidationObservation,
    ) -> Result<(), String> {
        let mut confidence = observation.confidence * 0.5;
        if confidence < 0.1 {
            confidence = 0.1;
        }
        let id = observation.id.clone();
        if !ibis_db::ids::is_safe_record_id(&id) {
            return Err(format!("unsafe observation id {id}"));
        }
        // Scenario: formats with 6 decimal places (`strconv.FormatFloat(…, 'f', 6, 64)`).
        let query = format!(
            "UPDATE {id} SET status = 'stale', confidence = {confidence:.6}, valid_until = time::now() + {NOISE_RETENTION}, updated_at = time::now();"
        );
        db.execute(&query).await.map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// WQ-9 T2.5: parses the hierarchical cluster key back into project/scope/
/// anchor/kind. `scope` may be `personal:<owner>`, so the split is from the
/// right (kind, anchor, rest) and the scope is the remainder after the
/// project.
fn parse_reflection_cluster(
    state: &ibis_search::memory::dynamics::repo::ClusterState,
    project_name: &str,
    momentum_hint: Option<f64>,
) -> Result<ReflectionCluster, String> {
    let anchor_key = state.anchor_key.clone().unwrap_or_default();
    let mut parts = anchor_key.rsplitn(3, ':');
    let kind = parts.next().unwrap_or_default().to_string();
    let anchor = parts.next().unwrap_or_default().to_string();
    let head = parts.next().unwrap_or_default().to_string();
    let head = head.strip_prefix("memory:").unwrap_or(&head);
    let (project, scope) = head.split_once(':').unwrap_or((head, "team"));
    if kind.is_empty() || anchor.is_empty() {
        return Err(format!(
            "reflection cluster {} has no memory anchor ({anchor_key:?})",
            state.id
        ));
    }
    Ok(ReflectionCluster {
        cluster_id: state.id.clone(),
        repo_id: state.project.clone().unwrap_or_default(),
        project: if project.is_empty() {
            project_name.to_string()
        } else {
            project.to_string()
        },
        scope: if scope.is_empty() {
            "team".to_string()
        } else {
            scope.to_string()
        },
        anchor_kind: state.anchor_kind.clone().unwrap_or_default(),
        anchor_key,
        anchor,
        kind,
        surprise_mean: state.surprise_mean,
        momentum_acc: momentum_hint.unwrap_or(state.momentum_acc),
        member_count: state.member_count,
        cooldown_secs: state.reflection_cooldown_secs.max(0) as u64,
    })
}

/// `true` when a reflection for this cluster already exists inside the
/// cooldown window (idempotent retry: no double supersession).
async fn reflection_exists(
    db: &Arc<dyn Executor>,
    cluster: &ReflectionCluster,
) -> Result<bool, String> {
    if cluster.cooldown_secs == 0 {
        return Ok(false);
    }
    let sql = format!(
        "SELECT id FROM memory WHERE kind = 'reasoning' AND status = 'current' \
           AND details.cluster_id = $cluster \
           AND created_at >= time::now() - {}s LIMIT 1;",
        cluster.cooldown_secs
    );
    let mut vars = ibis_db::executor::Vars::new();
    vars.insert(
        "cluster".into(),
        ibis_db::value::Value::from_t(cluster.cluster_id.as_str()),
    );
    let outcome = db
        .smart_query(&sql, vars)
        .await
        .map_err(|e| format!("reflection idempotency query: {e}"))?;
    Ok(ibis_search::rows::normalize_rows(&outcome).is_some_and(|rows| !rows.is_empty()))
}

/// Loads the invariant named by `params.invariant_id` (bounded, current).
async fn load_reflection_invariant(
    db: &Arc<dyn Executor>,
    invariant_id: Option<&str>,
) -> Result<Option<ReflectionInvariant>, String> {
    let Some(id) = invariant_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    if !ibis_db::ids::is_safe_record_id(id) {
        return Err(format!("unsafe invariant id {id:?}"));
    }
    let sql = format!("SELECT id, kind, title, content, structural_state FROM {id} LIMIT 1;");
    let outcome = db
        .smart_query(&sql, ibis_db::executor::Vars::new())
        .await
        .map_err(|e| format!("load reflection invariant: {e}"))?;
    let rows = outcome
        .rows::<ReflectionInvariantRow>(&sql)
        .map_err(|e| format!("decode reflection invariant: {e}"))?;
    Ok(rows.into_iter().next().map(|row| ReflectionInvariant {
        id: row
            .id
            .map(|id| ibis_db::ids::record_id_to_plain(&id))
            .unwrap_or_else(|| id.to_string()),
        kind: row.kind.unwrap_or_default(),
        title: row.title.unwrap_or_default(),
        content: row.content.unwrap_or_default(),
        structural_state: row.structural_state.unwrap_or_default(),
    }))
}

/// Narrows the same-kind window to the cluster's anchor when the anchor is a
/// directory, a session, a workstream or an issue. `None` means no anchor
/// filter matched (the caller keeps the bounded same-kind window).
async fn filter_reflection_anchor(
    db: &Arc<dyn Executor>,
    cluster: &ReflectionCluster,
    candidates: &[ReflectionCandidate],
) -> Result<Option<Vec<ReflectionCandidate>>, String> {
    let anchor = cluster.anchor.as_str();
    let by_path: Vec<ReflectionCandidate> = candidates
        .iter()
        .filter(|candidate| first_path_component(&candidate.source_path) == anchor)
        .cloned()
        .collect();
    if !by_path.is_empty() {
        return Ok(Some(by_path));
    }
    let by_session: Vec<ReflectionCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.session == anchor)
        .cloned()
        .collect();
    if !by_session.is_empty() {
        return Ok(Some(by_session));
    }
    if let Some(ids) = workstream_memory_ids(db, anchor).await? {
        let filtered: Vec<ReflectionCandidate> = candidates
            .iter()
            .filter(|candidate| ids.iter().any(|id| id == &candidate.id))
            .cloned()
            .collect();
        if !filtered.is_empty() {
            return Ok(Some(filtered));
        }
    }
    if let Some(ids) = issue_memory_ids(db, anchor).await? {
        let filtered: Vec<ReflectionCandidate> = candidates
            .iter()
            .filter(|candidate| ids.iter().any(|id| id == &candidate.id))
            .cloned()
            .collect();
        if !filtered.is_empty() {
            return Ok(Some(filtered));
        }
    }
    Ok(None)
}

/// `SELECT VALUE in FROM part_of_workstream WHERE out IN (SELECT VALUE id FROM
/// workstream WHERE name = $anchor)` — the anchor is the workstream name.
async fn workstream_memory_ids(
    db: &Arc<dyn Executor>,
    anchor: &str,
) -> Result<Option<Vec<String>>, String> {
    let sql = "SELECT VALUE in FROM part_of_workstream WHERE out IN \
               (SELECT VALUE id FROM workstream WHERE name = $anchor);";
    let mut vars = ibis_db::executor::Vars::new();
    vars.insert("anchor".into(), ibis_db::value::Value::from_t(anchor));
    let outcome = db
        .smart_query(sql, vars)
        .await
        .map_err(|e| format!("workstream anchor lookup: {e}"))?;
    Ok(record_ids_of(&outcome))
}

/// `SELECT VALUE in FROM derived_from WHERE out = issue:<anchor>` — the issue
/// key is the sanitized anchor (best effort; a missing issue is no filter).
async fn issue_memory_ids(
    db: &Arc<dyn Executor>,
    anchor: &str,
) -> Result<Option<Vec<String>>, String> {
    let issue_id = ibis_db::ids::format_record_id("issue", &ibis_db::ids::sanitize_id(anchor));
    let sql = format!("SELECT VALUE in FROM derived_from WHERE out = {issue_id};");
    let outcome = db
        .smart_query(&sql, ibis_db::executor::Vars::new())
        .await
        .map_err(|e| format!("issue anchor lookup: {e}"))?;
    Ok(record_ids_of(&outcome))
}

/// Extracts plain record ids from a `SELECT VALUE in` result.
fn record_ids_of(outcome: &ibis_db::executor::QueryOutcome) -> Option<Vec<String>> {
    let value = outcome.first()?;
    let ibis_db::value::Value::Array(items) = value else {
        return None;
    };
    let ids: Vec<String> = items
        .iter()
        .filter_map(|item| match item {
            ibis_db::value::Value::RecordId(id) => Some(ibis_db::ids::record_id_to_plain(id)),
            other => {
                let id = ibis_search::rows::scalar_string(other);
                (!id.is_empty()).then_some(id)
            }
        })
        .collect();
    (!ids.is_empty()).then_some(ids)
}

/// First component of a normalized path (`crates/ibis-db/src/lib.rs` →
/// `crates`); empty for a bare filename.
fn first_path_component(path: &str) -> String {
    let normalized = path.trim().replace('\\', "/");
    let mut parts = normalized
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".");
    let first = parts.next().unwrap_or_default();
    if parts.next().is_none() {
        return String::new();
    }
    first.to_string()
}

/// Resets the per-cluster reflection cooldown from the completion time.
async fn touch_reflection_cooldown(db: &Arc<dyn Executor>, cluster_id: &str) {
    if !ibis_db::ids::is_safe_record_id(cluster_id) {
        return;
    }
    let sql = format!(
        "UPDATE {cluster_id} SET last_reflection_at = time::now(), updated_at = time::now();"
    );
    let _ = db.smart_query(&sql, ibis_db::executor::Vars::new()).await;
}

/// Normalizes the model's invariant verdict to the closed vocabulary.
fn normalize_invariant_status(value: &str) -> String {
    match value.trim().to_lowercase().as_str() {
        "violated" => "violated".to_string(),
        "holds" => "holds".to_string(),
        "obsolete" => "obsolete".to_string(),
        _ => String::new(),
    }
}

/// Normalizes a title for the deterministic duplicate pre-match (C9):
/// lowercase, trimmed, path separators become spaces, whitespace collapsed,
/// trailing sentence punctuation stripped.
fn normalize_title(value: &str) -> String {
    let lowered = value.trim().to_lowercase();
    let spaced = lowered.replace(['\\', '/'], " ");
    let mut out = String::with_capacity(spaced.len());
    let mut previous_space = true;
    for ch in spaced.chars() {
        if ch.is_whitespace() {
            if !previous_space {
                out.push(' ');
                previous_space = true;
            }
        } else {
            out.push(ch);
            previous_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    // A title never ends in sentence punctuation; the first-line fallback
    // (sentence text) does. Strip it so "wizard discovery quirks." matches
    // the "Wizard discovery quirks" title it restates (C9).
    while out.ends_with(['.', '!', '?', ':', ';', ',']) {
        out.pop();
    }
    out
}

/// The observation title used by the deterministic pre-match (C9): the
/// stored title when present, otherwise the first content line capped at 80
/// characters — the same derivation the git claim store applies to untitled
/// rows.
fn observation_title(observation: &ConsolidationObservation) -> String {
    let stored = observation.title.trim();
    if !stored.is_empty() {
        return stored.to_string();
    }
    let first = observation
        .content
        .lines()
        .next()
        .unwrap_or_default()
        .trim();
    first.chars().take(80).collect()
}

/// C9: when a duplicate candidate shares the observation's normalized title,
/// the re-observation restates the same durable fact — merge into it without
/// an AI call (entity resolution). Ties resolve to the nearest candidate,
/// which is the first in the cosine-ordered window.
fn deterministic_title_match(
    observation: &ConsolidationObservation,
    duplicates: &[DuplicateMemory],
) -> Option<ConsolidationDecision> {
    let normalized = normalize_title(&observation_title(observation));
    if normalized.is_empty() {
        return None;
    }
    let candidate = duplicates
        .iter()
        .find(|duplicate| normalize_title(&duplicate.title) == normalized)?;
    Some(ConsolidationDecision {
        action: "merge".to_string(),
        kind: candidate.kind.clone(),
        title: candidate.title.clone(),
        content: candidate.content.clone(),
        confidence: observation.confidence,
        merge_with: candidate.id.clone(),
        valid_until: String::new(),
        details: serde_json::Value::Null,
        invariant_status: String::new(),
    })
}

/// Parses and validates the model's consolidation verdict
///
pub fn parse_consolidation_decision(text: &str) -> Result<ConsolidationDecision, String> {
    let mut text = text.trim().to_string();
    if let Some(stripped) = text.strip_prefix("```json") {
        text = stripped.to_string();
    }
    if let Some(stripped) = text.strip_prefix("```") {
        text = stripped.to_string();
    }
    if let Some(stripped) = text.strip_suffix("```") {
        text = stripped.to_string();
    }
    let mut decision: ConsolidationDecision =
        serde_json::from_str(text.trim()).map_err(|e| format!("parse decision JSON: {e}"))?;
    decision.action = decision.action.trim().to_lowercase();
    decision.kind = decision.kind.trim().to_lowercase();
    decision.merge_with = decision.merge_with.trim().to_string();
    match decision.action.as_str() {
        "noise" => return Ok(decision),
        "create" | "merge" => {}
        other => {
            return Err(format!("unsupported consolidation action {other:?}"));
        }
    }
    if !VALID_CONSOLIDATION_KINDS.contains(&decision.kind.as_str()) {
        return Err(format!("unsupported memory kind {:?}", decision.kind));
    }
    if decision.content.trim().is_empty() {
        return Err("consolidated content is empty".to_string());
    }
    if decision.confidence <= 0.0 || decision.confidence > 1.0 {
        decision.confidence = 0.6;
    }
    if !decision.valid_until.is_empty()
        && DateTime::parse_from_rfc3339(&decision.valid_until).is_err()
    {
        return Err(format!("invalid valid_until: {}", decision.valid_until));
    }
    Ok(decision)
}

fn contains_duplicate_id(duplicates: &[DuplicateMemory], id: &str) -> bool {
    duplicates.iter().any(|d| d.id == id)
}

/// D13 prompt stability: byte-stable instructions block for the consolidation
/// distill call site (the call site was already convention-shaped: stable
/// instructions first, variables after; the const pins it by construction).
/// The trailing "Return only JSON" schema stays the final line of the prompt.
const DISTILL_INSTRUCTIONS: &str = r#"Consolidate one raw software-project observation into durable memory.
Classify durable information as one of: decision, fix, constraint, rule, gotcha, design, fact, working_state, reasoning.
Use action "merge" only when a supplied candidate expresses the same durable fact; merge_with must be that candidate's exact ID.
Use action "noise" for routine command output, transient chatter, or information with no reusable value.
For create or merge, rewrite the content as a concise, self-contained statement. Set valid_until only for time-bounded information.
Fill "details" with the kind-specific structured keys when the observation supports them: decision -> scope (required), alternatives[] (array of strings), tradeoffs; fix -> root_cause (required), symptom, remedy; constraint -> applies_to[] (required, array of strings), until; rule -> enforcement (required). Use only the keys you can ground in the observation; omit the rest.
"#;

/// Assembles the distill prompt: byte-stable instructions → observation →
/// duplicates → the return-schema instruction last (D13).
fn build_distill_prompt(observation_content: &str, candidates_json: &str) -> String {
    format!(
        "{DISTILL_INSTRUCTIONS}\nOBSERVATION:\n{observation_content}\n\nPOSSIBLE DUPLICATES:\n{candidates_json}\n\nReturn only JSON:\n{{\"action\":\"create|merge|noise\",\"kind\":\"...\",\"title\":\"...\",\"content\":\"...\",\"confidence\":0.0,\"merge_with\":\"\",\"valid_until\":\"\",\"details\":{{}}}}"
    )
}

/// WQ-9 T2.5 D13 prompt stability: the byte-stable instructions block of the
/// reflection call site. The variable `SURPRISE:`/`INVARIANT:` context and the
/// return schema follow; two reflections with different clusters must share
/// this exact prefix.
pub const REFLECTION_INSTRUCTIONS: &str = r#"Reflect on one fast-weight memory cluster and produce durable reasoning for the project.
The SURPRISE: line summarizes the cluster's prediction error, momentum and event count. The INVARIANT: section names the slow invariant the cluster touched, or says none.
Do not restate raw observations. State what the cluster implies for future work: a reusable rule, a decision, a gotcha, or a reasoning trace.
Use action "merge" only when a supplied candidate expresses the same durable fact; merge_with must be that candidate's exact ID.
Use action "noise" when the cluster carries no durable signal.
When an INVARIANT is supplied, set invariant_status to "violated" when the evidence contradicts it, "obsolete" when it is superseded, or "holds" when it is confirmed.
For create or merge, rewrite the content as a concise, self-contained statement. Fill "details" only with keys you can ground in the cluster.
"#;

/// Assembles the reflection prompt (D13: stable instructions → `SURPRISE:` →
/// `INVARIANT:` → cluster memories/duplicates → return schema last).
pub fn build_reflection_prompt(
    cluster: &ReflectionCluster,
    candidates: &[ReflectionCandidate],
    invariant: Option<&ReflectionInvariant>,
    candidates_json: &str,
) -> String {
    let mut prompt = String::with_capacity(REFLECTION_INSTRUCTIONS.len() + 2_048);
    prompt.push_str(REFLECTION_INSTRUCTIONS);
    prompt.push_str(&format!(
        "\nSURPRISE: mean={:.3} momentum={:.3} events={} anchor={} scope={}\n",
        cluster.surprise_mean,
        cluster.momentum_acc,
        cluster.member_count,
        cluster.anchor,
        cluster.scope
    ));
    match invariant {
        Some(invariant) => prompt.push_str(&format!(
            "INVARIANT: id={} kind={} state={} title={}\n{}\n",
            invariant.id,
            invariant.kind,
            if invariant.structural_state.is_empty() {
                "valid"
            } else {
                invariant.structural_state.as_str()
            },
            invariant.title,
            invariant.content
        )),
        None => prompt.push_str("INVARIANT: none\n"),
    }
    prompt.push_str(&format!(
        "CLUSTER: id={} anchor_kind={} kind={} key={}\nMEMORIES:\n",
        cluster.cluster_id, cluster.anchor_kind, cluster.kind, cluster.anchor_key
    ));
    for candidate in candidates {
        prompt.push_str(&format!(
            "[{}] kind={} title={}\n{}\n",
            candidate.id, candidate.kind, candidate.title, candidate.content
        ));
    }
    prompt.push_str("\nPOSSIBLE DUPLICATES:\n");
    prompt.push_str(candidates_json);
    prompt.push_str(
        "\n\nReturn only JSON:\n{\"action\":\"create|merge|noise\",\"kind\":\"...\",\"title\":\"...\",\"content\":\"...\",\"confidence\":0.0,\"merge_with\":\"\",\"invariant_status\":\"violated|holds|obsolete|none\",\"details\":{}}",
    );
    prompt
}

/// D11 rubric: the closed `is_noise` question used by the shadow-mode
/// measurement and by `ibis eval decisions`. The rubric version lives in the
/// question text so a calibration dataset pins the exact wording.
pub fn is_noise_question() -> DecideQuestion {
    DecideQuestion::choice(
        IS_NOISE_QUESTION_ID,
        &format!(
            "Rubric {IS_NOISE_RUBRIC_VERSION}. Is the observation routine noise, or does it state a durable project fact, decision, fix, rule, constraint, gotcha, or design rationale worth keeping?"
        ),
        &[
            (
                "noise",
                "routine progress, transient working state, restated context, or content with no durable project value",
            ),
            (
                "durable",
                "a durable project fact, decision, fix, rule, constraint, gotcha, or design rationale worth keeping",
            ),
        ],
    )
}

/// D11 state for the `is_noise` decision: the observation plus the same
/// duplicate window the distillation prompt sees (ids, kinds, titles,
/// contents). Shared by shadow mode and the calibration runner so the
/// measurement matches production exactly.
pub fn build_is_noise_state(observation: &str, duplicates: &[DuplicateMemory]) -> String {
    let mut state = String::from("Observation:\n");
    state.push_str(observation.trim());
    state.push_str("\n\nExisting memories:\n");
    if duplicates.is_empty() {
        state.push_str("(none)");
    } else {
        for duplicate in duplicates {
            state.push_str(&format!(
                "- id: {}\n  kind: {}\n  title: {}\n  content: {}\n",
                duplicate.id, duplicate.kind, duplicate.title, duplicate.content
            ));
        }
    }
    state
}

/// D11 shadow comparison: `noise` vs any durable action (`create`/`merge`).
pub fn decide_shadow_record(
    observation_id: &str,
    decision: &ConsolidationDecision,
    answer: &DecideAnswer,
) -> DecideShadow {
    DecideShadow {
        observation_id: observation_id.to_string(),
        rubric: IS_NOISE_RUBRIC_VERSION.to_string(),
        decision_llm: decision.action.clone(),
        best: answer.best.clone(),
        probs: answer.probs.clone(),
        confidence: answer.confidence,
        agreement: (decision.action == "noise") == (answer.best == "noise"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use ibis_ai::types::{Candidate, Content, Part};
    use ibis_ai::AIProvider;
    use ibis_db::executor::{QueryOutcome, Vars};
    use ibis_db::value::Object;
    use ibis_db::value::RecordId;
    use ibis_db::value::ToSql as _;
    use ibis_db::Executor;

    /// D11 log capture: a global subscriber that records only the
    /// `decide_shadow` target events (structured fields as strings). A global
    /// subscriber avoids tracing's process-wide callsite-interest cache being
    /// poisoned by a no-op subscriber in another test; the buffer is shared,
    /// so each test filters by its own observation id.
    #[derive(Default)]
    struct CapturedEvent {
        fields: Vec<(String, String)>,
    }

    #[derive(Default)]
    struct FieldCapture {
        fields: Vec<(String, String)>,
    }

    impl tracing::field::Visit for FieldCapture {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.fields
                .push((field.name().to_string(), format!("{value:?}")));
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }

        fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }

        fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }
    }

    static DECIDE_SHADOW_EVENTS: std::sync::OnceLock<std::sync::Mutex<Vec<CapturedEvent>>> =
        std::sync::OnceLock::new();
    static DECIDE_SHADOW_CAPTURE: std::sync::Once = std::sync::Once::new();

    struct DecideShadowSubscriber {
        events: &'static std::sync::Mutex<Vec<CapturedEvent>>,
    }

    impl tracing::Subscriber for DecideShadowSubscriber {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            if event.metadata().target() != "decide_shadow" {
                return;
            }
            let mut capture = FieldCapture::default();
            event.record(&mut capture);
            self.events.lock().unwrap().push(CapturedEvent {
                fields: capture.fields,
            });
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    fn install_decide_shadow_capture() -> &'static std::sync::Mutex<Vec<CapturedEvent>> {
        DECIDE_SHADOW_CAPTURE.call_once(|| {
            let events = DECIDE_SHADOW_EVENTS.get_or_init(|| std::sync::Mutex::new(Vec::new()));
            // Another global subscriber in the test process would win; the
            // capture test then sees an empty buffer and fails loudly.
            let _ = tracing::subscriber::set_global_default(DecideShadowSubscriber { events });
        });
        DECIDE_SHADOW_EVENTS
            .get()
            .expect("capture buffer initialized")
    }

    /// D10 contract: team distillation declares tier M, personal keeps the
    /// tier-M provider but never falls back to cloud.
    #[test]
    fn consolidation_route_hints_are_tier_m() {
        assert_eq!(CONSOLIDATION_ROUTE_HINT, "local:M");
        assert_eq!(CONSOLIDATION_PERSONAL_ROUTE_HINT, "local_only:M");
    }

    /// Builds one object row from `(key, value)` pairs (lane-H test-support
    /// shape, duplicated locally because the crate is `pub(crate)`).
    fn obj(pairs: Vec<(&str, Value)>) -> Value {
        let mut o = Object::new();
        for (k, v) in pairs {
            o.insert(k, v);
        }
        Value::Object(o)
    }

    fn arr(values: Vec<Value>) -> Value {
        Value::from_t(values)
    }

    /// Renders a bound variable for assertions (string values verbatim, other
    /// shapes via the SQL rendering).
    fn var_str(v: &Value) -> String {
        v.as_string().cloned().unwrap_or_else(|| v.to_sql())
    }

    /// Scenario: consolidateDB: routes by SQL substring, records calls.
    struct ConsolidateDb {
        observations: Vec<Value>,
        duplicates: Vec<Value>,
        /// `pending_observation_projects` raw branch rows.
        pending_raw: Vec<Value>,
        /// `pending_observation_projects` derived branch rows.
        pending_derived: Vec<Value>,
        calls: std::sync::Mutex<Vec<(String, Vars)>>,
    }

    impl ConsolidateDb {
        fn new(observations: Vec<Value>, duplicates: Vec<Value>) -> Self {
            ConsolidateDb {
                observations,
                duplicates,
                pending_raw: Vec::new(),
                pending_derived: Vec::new(),
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        /// C8 §4.9: the two discovery branches of the daemon backlog.
        fn pending(mut self, raw: Vec<Value>, derived: Vec<Value>) -> Self {
            self.pending_raw = raw;
            self.pending_derived = derived;
            self
        }

        fn sql_calls(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(sql, _)| sql.clone())
                .collect()
        }

        fn vars_of(&self, fragment: &str) -> Vec<Vars> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(sql, _)| sql.contains(fragment))
                .map(|(_, vars)| vars.clone())
                .collect()
        }
    }

    #[async_trait]
    impl Executor for ConsolidateDb {
        async fn execute(&self, sql: &str) -> Result<QueryOutcome, ibis_db::DbError> {
            self.calls
                .lock()
                .unwrap()
                .push((sql.to_string(), Vars::new()));
            if sql.contains("GROUP BY project") {
                if sql.contains("store = 'derived'") {
                    return Ok(QueryOutcome::Single(arr(self.pending_derived.clone())));
                }
                return Ok(QueryOutcome::Single(arr(self.pending_raw.clone())));
            }
            if sql.contains("kind = 'observation'") {
                // Honor the SQL window: `consolidate_loop` bounds a pass with
                // `LIMIT <max_items>`, so the fake must not hand back more
                // rows than a real store would (WQ-12 T0.4 measures the cap).
                let mut rows = self.observations.clone();
                if let Some(limit) = sql
                    .split("LIMIT ")
                    .nth(1)
                    .and_then(|rest| rest.split(';').next())
                    .and_then(|value| value.trim().parse::<usize>().ok())
                {
                    rows.truncate(limit);
                }
                return Ok(QueryOutcome::Single(arr(rows)));
            }
            if sql.contains("kind != 'observation'") {
                return Ok(QueryOutcome::Single(arr(self.duplicates.clone())));
            }
            // Governance probes (add_memory's supersession check) mirror the
            // Scenario: fake: any `SELECT * FROM memory:<id>` returns a team row.
            if sql.starts_with("SELECT * FROM memory:") {
                let id = sql
                    .trim_start_matches("SELECT * FROM ")
                    .trim_end_matches(';');
                return Ok(QueryOutcome::Single(arr(vec![obj(vec![
                    ("id", Value::from_t(id)),
                    ("visibility", Value::from_t("team")),
                    ("owner", Value::from_t("agent")),
                ])])));
            }
            Ok(QueryOutcome::Single(Value::None))
        }

        async fn smart_query(
            &self,
            sql: &str,
            vars: Vars,
        ) -> Result<QueryOutcome, ibis_db::DbError> {
            self.calls.lock().unwrap().push((sql.to_string(), vars));
            if sql.contains("kind != 'observation'") {
                return Ok(QueryOutcome::Single(arr(self.duplicates.clone())));
            }
            Ok(QueryOutcome::Single(Value::None))
        }
    }

    /// Scenario: consolidateAI: records prompts and route hints.
    struct ConsolidateAi {
        responses: std::sync::Mutex<Vec<String>>,
        err: Option<String>,
        route_hints: std::sync::Mutex<Vec<String>>,
        prompts: std::sync::Mutex<Vec<String>>,
    }

    impl ConsolidateAi {
        fn new(responses: Vec<&str>) -> Self {
            ConsolidateAi {
                responses: std::sync::Mutex::new(responses.into_iter().map(String::from).collect()),
                err: None,
                route_hints: std::sync::Mutex::new(Vec::new()),
                prompts: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn failing() -> Self {
            let mut ai = Self::new(vec![]);
            ai.err = Some("offline".to_string());
            ai
        }
    }

    #[async_trait]
    impl AIProvider for ConsolidateAi {
        fn name(&self) -> &str {
            "consolidate-ai"
        }

        async fn is_functional(&self) -> bool {
            true
        }

        async fn embed_text(&self, _text: &str) -> Result<Vec<f32>, ibis_ai::AiError> {
            Ok(vec![0.1, 0.2])
        }

        async fn generate_content(
            &self,
            contents: &[Content],
            config: GenerationConfig,
        ) -> Result<Candidate, ibis_ai::AiError> {
            self.route_hints
                .lock()
                .unwrap()
                .push(config.route_hint.clone());
            if let Some(first) = contents.first() {
                if let Some(part) = first.parts.first() {
                    self.prompts.lock().unwrap().push(part.text.clone());
                }
            }
            if let Some(err) = &self.err {
                return Err(ibis_ai::AiError::other(err.clone()));
            }
            let response = {
                let mut guard = self.responses.lock().unwrap();
                if guard.is_empty() {
                    String::new()
                } else {
                    guard.remove(0)
                }
            };
            Ok(Candidate {
                content: Content {
                    role: "model".into(),
                    parts: vec![Part { text: response }],
                },
                ..Default::default()
            })
        }

        async fn stop(&self) {}
    }

    fn optimizer(db: Arc<ConsolidateDb>, ai: Arc<ConsolidateAi>) -> Optimizer {
        Optimizer::new(
            Some(db as Arc<dyn Executor>),
            Some(ai as Arc<dyn AIProvider>),
            None,
        )
    }

    fn assert_calls_contain(calls: &[String], fragments: &[&str]) {
        let joined = calls.join("\n");
        for fragment in fragments {
            assert!(
                joined.contains(fragment),
                "database calls missing {fragment:?}:\n{joined}"
            );
        }
    }

    fn assert_calls_missing(calls: &[String], fragment: &str) {
        let joined = calls.join("\n");
        assert!(
            !joined.contains(fragment),
            "database calls unexpectedly contain {fragment:?}:\n{joined}"
        );
    }

    /// WQ-12 T0.4: counts completed items so a test can measure the one-shot
    /// budget independently of the fake store.
    #[derive(Default)]
    struct CountingCheckpoint {
        items: std::sync::atomic::AtomicUsize,
    }

    impl CountingCheckpoint {
        fn items(&self) -> usize {
            self.items.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl PassCheckpoint for CountingCheckpoint {
        fn should_continue(&self) -> bool {
            true
        }

        fn item_done(&self, _item_id: &str, _outcome: &str, _items_total: usize) {
            self.items.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        fn scope_done(&self, _report: &crate::observations::ObservationPassReport) {}

        fn remaining_summaries(&self) -> Option<usize> {
            None
        }
    }

    /// WQ-12 T1.2: a `details.capture=session_delta` digest is not distilled
    /// as one memory — it goes through the multi-candidate extractor, writes
    /// every accepted candidate, and archives the digest.
    #[tokio::test]
    async fn session_digest_uses_the_multi_candidate_extractor() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:digest1")),
                (
                    "content",
                    Value::from_t(
                        "SESSION: sess-1\nHARNESS: cursor\n---\n[user] Never retry more than 3 times.\n[tool:StrReplace] input={\"path\":\"crates/ibis-db/src/exec.rs\"}",
                    ),
                ),
                ("embedding", Value::from_t(vec![0.1f64, 0.2])),
                ("owner", Value::from_t("agent")),
                ("visibility", Value::from_t("team")),
                ("capture", Value::from_t("session_delta")),
                ("capture_hash", Value::from_t("hash-1")),
                ("session", Value::from_t("sess-1")),
            ])],
            vec![obj(vec![
                ("id", Value::from_t("memory:existing")),
                ("kind", Value::from_t("rule")),
                ("title", Value::from_t("Never retry more than 3 times")),
                ("content", Value::from_t("Stop after 3 transaction conflicts.")),
                ("score", Value::from_t(0.91f64)),
            ])],
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"memories":[
                {"action":"create","kind":"rule","title":"Never retry more than 3 times","content":"Stop retrying a write after 3 transaction conflicts and surface the conflict.","confidence":0.9,"details":{"enforcement":"retry policy"},"evidence":[{"kind":"file","ref":"crates/ibis-db/src/exec.rs"}]},
                {"action":"create","kind":"fix","title":"Widen the retry predicate","content":"Match both the legacy and the 4.0 failed-transaction error strings.","confidence":0.8,"details":{"root_cause":"The predicate only matched the legacy string."},"evidence":[{"kind":"test","ref":"cargo test -p ibis-db retry"}]}
            ]}"#,
        ]));
        let opt = optimizer(db.clone(), ai.clone());

        opt.consolidate_loop("repo:⟨ibis⟩", 5, None)
            .await
            .expect("consolidate");
        let prompts = ai.prompts.lock().unwrap().clone();
        assert_eq!(prompts.len(), 1, "one extract prompt");
        assert!(prompts[0].contains("SESSION DIGEST:"), "{}", prompts[0]);
        assert!(prompts[0].contains("POSSIBLE DUPLICATES:"));
        assert!(prompts[0].contains("memory:existing"));
        let hints = ai.route_hints.lock().unwrap().clone();
        assert_eq!(hints, vec!["local:M".to_string()]);
        let calls = db.sql_calls();
        let creates = calls
            .iter()
            .filter(|sql| sql.contains("CREATE memory:"))
            .count();
        assert_eq!(creates, 2, "one row per accepted candidate: {calls:?}");
        assert_calls_contain(
            &calls,
            &[
                "UPDATE memory:digest1 SET status = 'archived'",
                "RELATE $mem->derived_from->memory:digest1",
            ],
        );
        let vars = db.vars_of("CREATE memory:");
        let details: String = vars
            .iter()
            .flat_map(|vars| {
                vars.iter()
                    .filter(|(key, _)| key.starts_with("det_"))
                    .map(|(_, value)| var_str(value))
            })
            .collect::<Vec<_>>()
            .join(" ");
        assert!(details.contains("accepted"), "{details}");
        assert!(
            details.contains("file:crates/ibis-db/src/exec.rs"),
            "{details}"
        );
        assert!(details.contains("memory:digest1"), "{details}");
    }

    /// Scenario: TestConsolidateLoopCreatesTypedMemoryUsingBulkLocal
    /// (add_memory SQL fragments updated to the lane-H bound-variable shape).
    #[tokio::test]
    async fn consolidate_loop_creates_typed_memory_using_local_m() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:obs1")),
                (
                    "content",
                    Value::from_t("The wizard crashes when discovery_root is empty."),
                ),
                ("embedding", Value::from_t(vec![0.1f64, 0.2])),
                ("owner", Value::from_t("agent")),
                ("visibility", Value::from_t("team")),
            ])],
            Vec::new(),
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{
                "action":"create",
                "kind":"fix",
                "title":"Guard empty discovery root",
                "content":"The setup wizard must guard an empty discovery_root before scanning.",
                "confidence":0.88,
                "valid_until":"2027-01-01T00:00:00Z"
            }"#,
        ]));
        let opt = optimizer(db.clone(), ai.clone());

        opt.consolidate_loop("repo:⟨ibis⟩", 5, None)
            .await
            .expect("ConsolidateLoop failed");
        let hints = ai.route_hints.lock().unwrap().clone();
        assert_eq!(hints, vec!["local:M".to_string()], "route hints: {hints:?}");
        let calls = db.sql_calls();
        assert_calls_contain(
            &calls,
            &[
                // add_memory supersession edge (lane-H bound-variable SQL).
                "RELATE $mem->supersedes->memory:obs1",
                // persist transaction: archive the source observation.
                "UPDATE memory:obs1 SET status = 'archived'",
                "valid_until = d'2027-01-01T00:00:00Z'",
            ],
        );
        // The distilled fields ride bound variables (F-002): verify values.
        let add_vars = db.vars_of("CREATE memory:");
        assert_eq!(add_vars.len(), 1, "one add_memory transaction: {calls:?}");
        assert_eq!(
            add_vars[0].get("kind").map(var_str).unwrap_or_default(),
            "fix"
        );
        assert!(
            add_vars[0]
                .get("content")
                .map(var_str)
                .unwrap_or_default()
                .contains("guard an empty discovery_root"),
            "content binding: {:?}",
            add_vars[0].get("content")
        );
    }

    /// C8 §4.9: `select_observations` (the distillation drain) must exclude
    /// derived observations — otherwise the consolidation would distill the
    /// observation engine's own artifacts and the daemon would see a
    /// perpetual backlog.
    #[tokio::test]
    async fn select_observations_excludes_derived() {
        let db = Arc::new(ConsolidateDb::new(Vec::new(), Vec::new()));
        let opt = optimizer(db.clone(), Arc::new(ConsolidateAi::new(vec![])));
        let exec: Arc<dyn Executor> = db.clone();
        let observations = opt
            .select_observations(&exec, "obs_repo", 5)
            .await
            .expect("select observations");
        assert!(observations.is_empty());
        let calls = db.sql_calls();
        let query = calls
            .iter()
            .find(|q| q.contains("kind = 'observation'"))
            .expect("selection query");
        assert!(
            query.contains("(store = NONE OR store != 'derived')"),
            "the drain must exclude derived observations: {query}"
        );
        assert!(query.contains("status = 'current'"), "{query}");
    }

    /// C8 §4.9: the daemon discovers work from BOTH discovery branches — the
    /// raw backlog and the derived backlog (stale / fallback summary /
    /// missing embedding) — deduplicated in Rust. Without the second branch a
    /// project whose only work is derived observations never runs the pass.
    #[tokio::test]
    async fn pending_projects_includes_stale_derived() {
        let repo_row = |key: &str| {
            obj(vec![(
                "project",
                Value::RecordId(RecordId::new("repo", key)),
            )])
        };
        let db = Arc::new(ConsolidateDb::new(Vec::new(), Vec::new()).pending(
            vec![repo_row("raw_repo")],
            vec![repo_row("stale_repo"), repo_row("raw_repo")],
        ));
        let opt = optimizer(db.clone(), Arc::new(ConsolidateAi::new(vec![])));
        let projects = opt
            .pending_observation_projects()
            .await
            .expect("pending projects");
        assert_eq!(
            projects,
            vec!["repo:raw_repo".to_string(), "repo:stale_repo".to_string()]
        );

        let calls = db.sql_calls();
        let raw = calls
            .iter()
            .find(|q| {
                q.contains("GROUP BY project") && q.contains("(store = NONE OR store != 'derived')")
            })
            .expect("raw branch");
        assert!(
            raw.contains("(store = NONE OR store != 'derived')"),
            "{raw}"
        );
        let derived = calls
            .iter()
            .find(|q| q.contains("store = 'derived'"))
            .expect("derived branch");
        assert!(derived.contains("kind = 'observation'"), "{derived}");
        assert!(
            derived.contains("status IN ['current', 'stale']"),
            "archived/superseded rows must be excluded: {derived}"
        );
        assert!(derived.contains("status = 'stale'"), "{derived}");
        assert!(
            derived.contains("details.generated_by = 'fallback'"),
            "{derived}"
        );
        assert!(derived.contains("embedding = NONE"), "{derived}");
    }

    /// One simulated `memory` row for the discovery predicates.
    struct BacklogRow {
        project: &'static str,
        kind: &'static str,
        status: &'static str,
        store: Option<&'static str>,
        generated_by: Option<&'static str>,
        has_embedding: bool,
    }

    /// Predicate-aware fake for `pending_observation_projects`: evaluates the
    /// same bounds as the SQL against simulated rows, so the
    /// archived/superseded exclusion is exercised as behavior and not only
    /// asserted as query text.
    struct BacklogDb(Vec<BacklogRow>);

    #[async_trait]
    impl Executor for BacklogDb {
        async fn execute(&self, sql: &str) -> Result<QueryOutcome, ibis_db::DbError> {
            if !sql.contains("GROUP BY project") {
                return Ok(QueryOutcome::Single(Value::None));
            }
            let derived = sql.contains("store = 'derived'");
            let mut projects: Vec<Value> = Vec::new();
            let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for row in &self.0 {
                let pending = if derived {
                    row.kind == "observation"
                        && row.store == Some("derived")
                        && matches!(row.status, "current" | "stale")
                        && (row.status == "stale"
                            || row.generated_by == Some("fallback")
                            || !row.has_embedding)
                } else {
                    row.kind == "observation"
                        && row.status == "current"
                        && row.store != Some("derived")
                };
                if pending && seen.insert(row.project) {
                    projects.push(obj(vec![(
                        "project",
                        Value::RecordId(RecordId::new("repo", row.project)),
                    )]));
                }
            }
            Ok(QueryOutcome::Single(arr(projects)))
        }

        async fn smart_query(
            &self,
            _sql: &str,
            _vars: Vars,
        ) -> Result<QueryOutcome, ibis_db::DbError> {
            Ok(QueryOutcome::Single(Value::None))
        }
    }

    /// Review fix: archived/superseded derived rows with a fallback summary or
    /// no embedding must not keep their project selected forever; current and
    /// stale derived rows still select theirs.
    #[tokio::test]
    async fn pending_projects_excludes_archived_and_superseded_derived() {
        let db = Arc::new(BacklogDb(vec![
            BacklogRow {
                project: "archived_repo",
                kind: "observation",
                status: "archived",
                store: Some("derived"),
                generated_by: Some("fallback"),
                has_embedding: false,
            },
            BacklogRow {
                project: "superseded_repo",
                kind: "observation",
                status: "superseded",
                store: Some("derived"),
                generated_by: None,
                has_embedding: false,
            },
            // Archived raw rows stay excluded by the unchanged raw branch.
            BacklogRow {
                project: "archived_raw_repo",
                kind: "observation",
                status: "archived",
                store: None,
                generated_by: None,
                has_embedding: true,
            },
            BacklogRow {
                project: "stale_repo",
                kind: "observation",
                status: "stale",
                store: Some("derived"),
                generated_by: None,
                has_embedding: true,
            },
            BacklogRow {
                project: "fallback_repo",
                kind: "observation",
                status: "current",
                store: Some("derived"),
                generated_by: Some("fallback"),
                has_embedding: true,
            },
            BacklogRow {
                project: "noembed_repo",
                kind: "observation",
                status: "current",
                store: Some("derived"),
                generated_by: None,
                has_embedding: false,
            },
            BacklogRow {
                project: "raw_repo",
                kind: "observation",
                status: "current",
                store: None,
                generated_by: None,
                has_embedding: true,
            },
        ]));
        let opt = Optimizer::new(Some(db as Arc<dyn Executor>), None, None);

        let projects = opt
            .pending_observation_projects()
            .await
            .expect("pending projects");
        assert_eq!(
            projects,
            vec![
                "repo:raw_repo".to_string(),
                "repo:stale_repo".to_string(),
                "repo:fallback_repo".to_string(),
                "repo:noembed_repo".to_string(),
            ],
            "the full record id is carried; archived/superseded derived rows must not select their project"
        );
    }

    /// D11 contract: the shadow measurement is tier-S local-only.
    #[test]
    fn decide_shadow_route_hints_are_tier_s() {
        assert_eq!(DECIDE_SHADOW_ROUTE_HINT, "local_only:S");
        assert_eq!(IS_NOISE_QUESTION_ID, "is_noise");
        assert_eq!(IS_NOISE_RUBRIC_VERSION, "is_noise.v1");
    }

    /// D11 rubric: closed two-option question with a versioned instruction.
    #[test]
    fn is_noise_question_is_closed_and_versioned() {
        let question = is_noise_question();
        assert_eq!(question.id, IS_NOISE_QUESTION_ID);
        assert!(question.instructions.contains(IS_NOISE_RUBRIC_VERSION));
        match question.kind {
            ibis_ai::decide::DecideKind::Choice(options) => {
                let ids: Vec<&str> = options.iter().map(|(id, _)| id.as_str()).collect();
                assert_eq!(ids, vec!["noise", "durable"]);
            }
            other => panic!("expected a choice question, got {other:?}"),
        }
    }

    /// D11 state builder: observation + duplicate window, explicit empty case.
    #[test]
    fn is_noise_state_matches_the_duplicate_window() {
        let empty = build_is_noise_state("Ran the tests again.", &[]);
        assert!(empty.starts_with("Observation:\nRan the tests again."));
        assert!(empty.ends_with("Existing memories:\n(none)"));

        let duplicates = [DuplicateMemory {
            id: "memory:fix1".into(),
            kind: "fix".into(),
            title: "Setup crash".into(),
            content: "Setup crashes on empty root.".into(),
            score: 0.96,
        }];
        let state = build_is_noise_state("Empty roots crash setup.", &duplicates);
        assert!(state.contains("- id: memory:fix1"));
        assert!(state.contains("kind: fix"));
        assert!(state.contains("title: Setup crash"));
        assert!(state.contains("content: Setup crashes on empty root."));
    }

    /// D11 agreement: noise vs any durable action.
    #[test]
    fn shadow_agreement_maps_noise_to_noise() {
        let answer = DecideAnswer {
            probs: [("durable".to_string(), 0.9), ("noise".to_string(), 0.1)]
                .into_iter()
                .collect(),
            best: "durable".into(),
            confidence: 0.8,
        };
        let mut decision = ConsolidationDecision {
            action: "create".into(),
            ..Default::default()
        };
        let record = decide_shadow_record("memory:obs1", &decision, &answer);
        assert!(record.agreement);
        assert_eq!(record.rubric, IS_NOISE_RUBRIC_VERSION);

        decision.action = "noise".into();
        let record = decide_shadow_record("memory:obs1", &decision, &answer);
        assert!(!record.agreement);
    }

    /// D11 shadow mode: the generative decision is unchanged, the extra
    /// `decide()` call is logged on tier S, and the same fix is persisted.
    #[tokio::test]
    async fn shadow_mode_measures_decide_without_changing_the_decision() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:obs1")),
                (
                    "content",
                    Value::from_t("The wizard crashes when discovery_root is empty."),
                ),
                ("embedding", Value::from_t(vec![0.1f64, 0.2])),
                ("owner", Value::from_t("agent")),
                ("visibility", Value::from_t("team")),
            ])],
            Vec::new(),
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{
                "action":"create",
                "kind":"fix",
                "title":"Guard empty discovery root",
                "content":"The setup wizard must guard an empty discovery_root before scanning.",
                "confidence":0.88,
                "details":{"root_cause":"empty discovery_root"}
            }"#,
            r#"{"is_noise":{"probs":{"noise":0.1,"durable":0.9}}}"#,
        ]));
        let mut opt = optimizer(db.clone(), ai.clone());
        opt.decide_shadow = true;

        opt.consolidate_loop("repo:⟨ibis⟩", 5, None)
            .await
            .expect("ConsolidateLoop failed");
        let hints = ai.route_hints.lock().unwrap().clone();
        assert_eq!(
            hints,
            vec!["local:M".to_string(), "local_only:S".to_string()],
            "distill then local-only shadow decide: {hints:?}"
        );
        let prompts = ai.prompts.lock().unwrap().clone();
        assert_eq!(prompts.len(), 2, "one distill + one shadow decide");
        assert!(prompts[1].contains("\n\nSTATE:\n"));
        assert!(prompts[1].contains("Existing memories:\n(none)"));

        // Behavior unchanged: the generative verdict still persists the fix.
        let add_vars = db.vars_of("CREATE memory:");
        assert_eq!(add_vars.len(), 1, "one memory written");
        assert_eq!(
            add_vars[0].get("kind").map(var_str).unwrap_or_default(),
            "fix"
        );
    }

    /// D11 shadow mode: the structured `decide_shadow` log line carries the
    /// agreement data the activation phase needs.
    #[tokio::test]
    async fn shadow_mode_emits_the_decide_shadow_log() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:obs_log")),
                ("content", Value::from_t("Some durable observation.")),
                ("embedding", Value::from_t(vec![0.1f64, 0.2])),
                ("owner", Value::from_t("agent")),
                ("visibility", Value::from_t("team")),
            ])],
            Vec::new(),
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"action":"create","kind":"fact","title":"t","content":"c","confidence":0.8}"#,
            r#"{"is_noise":{"probs":{"noise":0.2,"durable":0.8}}}"#,
        ]));
        let mut opt = optimizer(db, ai);
        opt.decide_shadow = true;

        let events = install_decide_shadow_capture();
        events.lock().unwrap().clear();
        opt.consolidate_loop("repo:⟨ibis⟩", 5, None)
            .await
            .expect("ConsolidateLoop failed");

        let captured = events.lock().unwrap();
        let matching: Vec<&CapturedEvent> = captured
            .iter()
            .filter(|event| {
                event
                    .fields
                    .iter()
                    .any(|(name, value)| name == "observation" && value == "memory:obs_log")
            })
            .collect();
        assert_eq!(matching.len(), 1, "one decide_shadow event");
        let fields: std::collections::BTreeMap<&str, &str> = matching[0]
            .fields
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(fields.get("decision_llm"), Some(&"create"));
        assert_eq!(fields.get("best"), Some(&"durable"));
        assert_eq!(fields.get("agreement"), Some(&"true"));
        assert_eq!(fields.get("rubric"), Some(&IS_NOISE_RUBRIC_VERSION));
        assert!(fields.contains_key("probs"));
        assert!(fields.contains_key("confidence"));
    }

    /// D11 shadow mode: a failing decide call never changes the decision and
    /// disables the measurement for the rest of the pass (one warn, no more
    /// tier-S calls).
    #[tokio::test]
    async fn shadow_mode_failure_keeps_the_generative_path() {
        let db = Arc::new(ConsolidateDb::new(
            vec![
                obj(vec![
                    ("id", Value::from_t("memory:obs1")),
                    ("content", Value::from_t("First durable observation.")),
                    ("embedding", Value::from_t(vec![0.1f64, 0.2])),
                    ("owner", Value::from_t("agent")),
                    ("visibility", Value::from_t("team")),
                ]),
                obj(vec![
                    ("id", Value::from_t("memory:obs2")),
                    ("content", Value::from_t("Second durable observation.")),
                    ("embedding", Value::from_t(vec![0.3f64, 0.4])),
                    ("owner", Value::from_t("agent")),
                    ("visibility", Value::from_t("team")),
                ]),
            ],
            Vec::new(),
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"action":"create","kind":"fact","title":"one","content":"one","confidence":0.8}"#,
            "not json",
            r#"{"action":"create","kind":"fact","title":"two","content":"two","confidence":0.8}"#,
        ]));
        let mut opt = optimizer(db.clone(), ai.clone());
        opt.decide_shadow = true;

        opt.consolidate_loop("repo:⟨ibis⟩", 5, None)
            .await
            .expect("shadow failure stays contained");
        let hints = ai.route_hints.lock().unwrap().clone();
        assert_eq!(
            hints,
            vec![
                "local:M".to_string(),
                "local_only:S".to_string(),
                "local:M".to_string()
            ],
            "shadow is skipped after the first failure: {hints:?}"
        );
        assert_eq!(
            db.vars_of("CREATE memory:").len(),
            2,
            "both generative decisions persisted"
        );
    }

    /// D11 shadow mode: personal observations never leave the machine.
    #[tokio::test]
    async fn shadow_mode_routes_personal_content_local_only() {
        let db = Arc::new(ConsolidateDb::new(Vec::new(), Vec::new()));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"is_noise":{"probs":{"noise":0.2,"durable":0.8}}}"#,
        ]));
        let opt = optimizer(db, ai.clone());
        let observation = ConsolidationObservation {
            id: "memory:obs1".into(),
            content: "A personal note.".into(),
            owner: "agent".into(),
            visibility: "personal".into(),
            ..Default::default()
        };
        let decision = ConsolidationDecision {
            action: "create".into(),
            ..Default::default()
        };
        let shadow = opt
            .shadow_decide(&observation, &[], &decision)
            .await
            .expect("shadow decide");
        assert_eq!(
            ai.route_hints.lock().unwrap().clone(),
            vec!["local_only:S".to_string()]
        );
        assert!(shadow.agreement);
    }

    /// C7 strict mode: the distillation retries ONCE when the per-kind
    /// required details keys are missing, then persists the grounded details.
    #[tokio::test]
    async fn strict_details_retry_once_and_persist_grounded_details() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:obs1")),
                (
                    "content",
                    Value::from_t("The wizard crashes when discovery_root is empty."),
                ),
                ("embedding", Value::from_t(vec![0.1f64, 0.2])),
                ("owner", Value::from_t("agent")),
                ("visibility", Value::from_t("team")),
            ])],
            Vec::new(),
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"action":"create","kind":"fix","title":"t","content":"c","confidence":0.8}"#,
            r#"{"action":"create","kind":"fix","title":"t","content":"c","confidence":0.8,"details":{"root_cause":"empty discovery root"}}"#,
        ]));
        let mut opt = optimizer(db.clone(), ai.clone());
        opt.schema_enforcement = ibis_search::memory::details::SchemaEnforcement::Strict;
        opt.consolidate_loop("repo:⟨ibis⟩", 5, None)
            .await
            .expect("retry succeeds");
        assert_eq!(
            ai.prompts.lock().unwrap().len(),
            2,
            "strict mode retries the distillation exactly once"
        );
        let add_vars = db.vars_of("CREATE memory:");
        assert_eq!(add_vars.len(), 1, "one add_memory transaction");
        assert!(
            add_vars[0]
                .values()
                .any(|v| matches!(v, Value::String(s) if s == "empty discovery root")),
            "details bind on the write: {:?}",
            add_vars[0]
        );
        let calls = db.sql_calls();
        assert!(
            calls.join("\n").contains("details.root_cause = $det_0"),
            "details ride dotted fields: {calls:?}"
        );
    }

    /// C7 strict mode: a second missing-details verdict gives up (item-level
    /// failure, the loop stays healthy) and no memory is written.
    #[tokio::test]
    async fn strict_details_gives_up_after_one_retry() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:obs1")),
                ("content", Value::from_t("Some observation body.")),
                ("embedding", Value::from_t(vec![0.1f64, 0.2])),
                ("owner", Value::from_t("agent")),
                ("visibility", Value::from_t("team")),
            ])],
            Vec::new(),
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"action":"create","kind":"fix","title":"t","content":"c","confidence":0.8}"#,
            r#"{"action":"create","kind":"fix","title":"t","content":"c","confidence":0.8}"#,
        ]));
        let mut opt = optimizer(db.clone(), ai.clone());
        opt.schema_enforcement = ibis_search::memory::details::SchemaEnforcement::Strict;
        opt.consolidate_loop("repo:⟨ibis⟩", 5, None)
            .await
            .expect("item-level failure stays contained");
        assert_eq!(ai.prompts.lock().unwrap().len(), 2, "no third attempt");
        assert!(
            db.vars_of("CREATE memory:").is_empty(),
            "no memory written after the failed retry"
        );
    }

    /// Scenario: TestConsolidateLoopMergesWithCurrentDuplicate.
    #[tokio::test]
    async fn consolidate_loop_merges_with_current_duplicate() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:obs1")),
                ("content", Value::from_t("Empty roots crash setup.")),
                ("embedding", Value::from_t(vec![0.1f64, 0.2])),
            ])],
            vec![obj(vec![
                ("id", Value::from_t("memory:fix1")),
                ("kind", Value::from_t("fix")),
                ("title", Value::from_t("Setup crash")),
                ("content", Value::from_t("Setup crashes on empty root.")),
                ("score", Value::from_t(0.96f64)),
            ])],
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{
                "action":"merge",
                "kind":"fix",
                "title":"Guard empty setup roots",
                "content":"Setup must validate that discovery_root is non-empty before scanning.",
                "confidence":0.94,
                "merge_with":"memory:fix1"
            }"#,
        ]));
        let opt = optimizer(db.clone(), ai.clone());

        opt.consolidate_loop("repo:⟨repo⟩", 10, None)
            .await
            .expect("ConsolidateLoop failed");
        let prompts = ai.prompts.lock().unwrap().clone();
        assert_eq!(prompts.len(), 1, "one distillation prompt");
        assert!(
            prompts[0].contains("memory:fix1"),
            "expected duplicate candidate in distillation prompt: {}",
            prompts[0]
        );
        let calls = db.sql_calls();
        assert_calls_contain(
            &calls,
            &[
                // add_memory supersedes the merged duplicate.
                "RELATE $mem->supersedes->memory:fix1",
                // persist transaction also supersedes the source observation.
                "RELATE memory:",
                "->supersedes->memory:obs1",
                "UPDATE memory:obs1 SET status = 'archived'",
            ],
        );
    }

    /// C9: candidates below `dup_similarity_min` never reach the prompt; the
    /// config knob retains them when lowered. Zero-candidate observations
    /// still distill, with `POSSIBLE DUPLICATES: []`.
    #[tokio::test]
    async fn find_duplicate_memories_applies_threshold() {
        let make_rows = || {
            (
                vec![obj(vec![
                    ("id", Value::from_t("memory:obs1")),
                    ("content", Value::from_t("Wizard discovery quirks noted.")),
                    ("embedding", Value::from_t(vec![0.1f64, 0.2])),
                ])],
                vec![obj(vec![
                    ("id", Value::from_t("memory:fix1")),
                    ("kind", Value::from_t("fix")),
                    ("title", Value::from_t("Setup crash")),
                    ("content", Value::from_t("Setup crashes on empty root.")),
                    ("score", Value::from_t(0.5f64)),
                ])],
            )
        };

        // Default floor 0.80: the 0.5-scoring candidate is dropped; the
        // distillation still runs, with an empty candidate list.
        let (observations, duplicates) = make_rows();
        let db = Arc::new(ConsolidateDb::new(observations, duplicates));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"action":"create","kind":"fix","title":"Guard empty roots","content":"Validate discovery_root before scanning.","confidence":0.9}"#,
        ]));
        let opt = optimizer(db.clone(), ai.clone());
        opt.consolidate_loop("repo:⟨repo⟩", 10, None)
            .await
            .expect("loop failed");
        let prompts = ai.prompts.lock().unwrap().clone();
        assert_eq!(prompts.len(), 1, "distillation still runs");
        assert!(
            prompts[0].contains("POSSIBLE DUPLICATES:\n[]"),
            "below-threshold candidates must be dropped: {}",
            prompts[0]
        );
        let calls = db.sql_calls();
        assert_calls_missing(&calls, "supersedes->memory:fix1");

        // The config knob (`Optimizer.dup_similarity_min`) retains the
        // candidate when lowered to the candidate's score.
        let (observations, duplicates) = make_rows();
        let db = Arc::new(ConsolidateDb::new(observations, duplicates));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"action":"merge","kind":"fix","title":"Guard empty setup roots","content":"Setup must validate that discovery_root is non-empty before scanning.","confidence":0.94,"merge_with":"memory:fix1"}"#,
        ]));
        let mut opt = optimizer(db.clone(), ai.clone());
        opt.dup_similarity_min = 0.5;
        opt.consolidate_loop("repo:⟨repo⟩", 10, None)
            .await
            .expect("loop failed");
        let prompts = ai.prompts.lock().unwrap().clone();
        assert!(
            prompts[0].contains("memory:fix1"),
            "candidate at the configured floor must be kept: {}",
            prompts[0]
        );
        assert_calls_contain(&db.sql_calls(), &["RELATE $mem->supersedes->memory:fix1"]);
    }

    /// F6: the explicit pass floor overrides the optimizer config for one
    /// pass, in both directions. The daemon loop (`None`) keeps the config.
    #[tokio::test]
    async fn consolidate_loop_with_similarity_overrides_the_config_floor() {
        let make_rows = || {
            (
                vec![obj(vec![
                    ("id", Value::from_t("memory:obs1")),
                    ("content", Value::from_t("Wizard discovery quirks noted.")),
                    ("embedding", Value::from_t(vec![0.1f64, 0.2])),
                ])],
                vec![obj(vec![
                    ("id", Value::from_t("memory:fix1")),
                    ("kind", Value::from_t("fix")),
                    ("title", Value::from_t("Setup crash")),
                    ("content", Value::from_t("Setup crashes on empty root.")),
                    ("score", Value::from_t(0.5f64)),
                ])],
            )
        };

        // Explicit 0.40 floor: the 0.5 candidate reaches the prompt and the
        // merge persists, even though the config floor is the default 0.80.
        let (observations, duplicates) = make_rows();
        let db = Arc::new(ConsolidateDb::new(observations, duplicates));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"action":"merge","kind":"fix","title":"Guard empty setup roots","content":"Setup must validate that discovery_root is non-empty before scanning.","confidence":0.94,"merge_with":"memory:fix1"}"#,
        ]));
        let opt = optimizer(db.clone(), ai.clone());
        assert!((opt.dup_similarity_min - 0.80).abs() < f64::EPSILON);
        opt.consolidate_loop_with_similarity("repo:⟨repo⟩", 10, None, Some(0.40))
            .await
            .expect("loop failed");
        let prompts = ai.prompts.lock().unwrap().clone();
        assert!(
            prompts[0].contains("memory:fix1"),
            "explicit floor 0.40 must retain the 0.5 candidate: {}",
            prompts[0]
        );
        assert_calls_contain(&db.sql_calls(), &["RELATE $mem->supersedes->memory:fix1"]);

        // Explicit 0.90 floor: the same candidate is dropped even if the
        // config floor is lowered to 0.40.
        let (observations, duplicates) = make_rows();
        let db = Arc::new(ConsolidateDb::new(observations, duplicates));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"action":"create","kind":"fix","title":"Guard empty roots","content":"Validate discovery_root before scanning.","confidence":0.9}"#,
        ]));
        let mut opt = optimizer(db.clone(), ai.clone());
        opt.dup_similarity_min = 0.40;
        opt.consolidate_loop_with_similarity("repo:⟨repo⟩", 10, None, Some(0.90))
            .await
            .expect("loop failed");
        let prompts = ai.prompts.lock().unwrap().clone();
        assert!(
            prompts[0].contains("POSSIBLE DUPLICATES:\n[]"),
            "explicit floor 0.90 must drop the 0.5 candidate: {}",
            prompts[0]
        );
        assert_calls_missing(&db.sql_calls(), "supersedes->memory:fix1");
    }

    /// C9: an observation whose normalized title equals a candidate's merges
    /// deterministically — zero AI calls, same persist flow as an LLM merge.
    #[tokio::test]
    async fn deterministic_title_match_skips_llm() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:obs1")),
                ("title", Value::from_t("Setup  Crash")),
                (
                    "content",
                    Value::from_t("Setup crashes when roots are empty."),
                ),
                ("embedding", Value::from_t(vec![0.1f64, 0.2])),
                ("confidence", Value::from_t(0.5f64)),
            ])],
            vec![obj(vec![
                ("id", Value::from_t("memory:fix1")),
                ("kind", Value::from_t("fix")),
                ("title", Value::from_t("setup/crash")),
                ("content", Value::from_t("Setup crashes on empty root.")),
                ("score", Value::from_t(0.9f64)),
            ])],
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![]));
        let opt = optimizer(db.clone(), ai.clone());

        opt.consolidate_loop("repo:⟨repo⟩", 10, None)
            .await
            .expect("ConsolidateLoop failed");
        assert!(
            ai.prompts.lock().unwrap().is_empty() && ai.route_hints.lock().unwrap().is_empty(),
            "a deterministic title match must not call the AI"
        );
        let calls = db.sql_calls();
        assert_calls_contain(
            &calls,
            &[
                "RELATE $mem->supersedes->memory:fix1",
                "UPDATE memory:obs1 SET status = 'archived'",
            ],
        );
        let add_vars = db.vars_of("CREATE memory:");
        assert_eq!(add_vars.len(), 1, "one add_memory transaction: {calls:?}");
        assert_eq!(
            add_vars[0].get("kind").map(var_str).unwrap_or_default(),
            "fix",
            "deterministic merge keeps the candidate's kind"
        );
        assert_eq!(
            add_vars[0].get("content").map(var_str).unwrap_or_default(),
            "Setup crashes on empty root.",
            "deterministic merge keeps the candidate's durable content"
        );
    }

    /// C9: untitled observations fall back to the first content line (the
    /// claim-store first_line convention) for the deterministic pre-match.
    #[tokio::test]
    async fn deterministic_title_match_falls_back_to_first_line() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:obs1")),
                ("content", Value::from_t("Wizard discovery quirks.")),
                ("embedding", Value::from_t(vec![0.1f64, 0.2])),
            ])],
            vec![obj(vec![
                ("id", Value::from_t("memory:fact1")),
                ("kind", Value::from_t("fact")),
                ("title", Value::from_t("WIZARD\\DISCOVERY  QUIRKS")),
                ("content", Value::from_t("Discovery quirks are known.")),
                ("score", Value::from_t(0.85f64)),
            ])],
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![]));
        let opt = optimizer(db.clone(), ai.clone());

        opt.consolidate_loop("repo:⟨repo⟩", 10, None)
            .await
            .expect("ConsolidateLoop failed");
        assert!(
            ai.prompts.lock().unwrap().is_empty(),
            "the first-line fallback must still match deterministically"
        );
        let add_vars = db.vars_of("CREATE memory:");
        assert_eq!(add_vars.len(), 1, "one add_memory transaction");
        assert_eq!(
            add_vars[0].get("title").map(var_str).unwrap_or_default(),
            "WIZARD\\DISCOVERY  QUIRKS",
            "the candidate title is preserved verbatim"
        );
    }

    /// C9: title normalization — lowercase, trim, path separators become
    /// spaces, whitespace collapsed, trailing sentence punctuation stripped.
    #[test]
    fn normalize_title_collapses_separators_and_whitespace() {
        assert_eq!(
            normalize_title("  Path\\to/Thing   weird "),
            "path to thing weird"
        );
        assert_eq!(normalize_title("Setup crashes."), "setup crashes");
        assert_eq!(normalize_title(""), "");
        assert_eq!(normalize_title("   "), "");
        assert_eq!(normalize_title("..."), "");
    }

    /// Scenario: TestConsolidateLoopDecaysNoise.
    #[tokio::test]
    async fn consolidate_loop_decays_noise() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:obs1")),
                ("content", Value::from_t("Command completed.")),
                ("confidence", Value::from_t(0.5f64)),
                ("embedding", Value::from_t(vec![0.1f64])),
            ])],
            Vec::new(),
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"action":"noise","reason":"routine tool output"}"#,
        ]));
        let opt = optimizer(db.clone(), ai.clone());

        opt.consolidate_loop("repo:⟨repo⟩", 10, None)
            .await
            .expect("ConsolidateLoop failed");
        let calls = db.sql_calls();
        assert_calls_contain(
            &calls,
            &[
                "UPDATE memory:obs1 SET status = 'stale'",
                "confidence = 0.250000",
                "valid_until = time::now() + 7d",
            ],
        );
    }

    /// WQ-12 T0.4: a client-surface one-shot pass is hard-capped at
    /// `MAX_ONE_SHOT_ITEMS`, whatever the caller asks for. The fake honors
    /// the SQL `LIMIT`, so the completed-item count is the real budget.
    #[tokio::test]
    async fn one_shot_pass_is_bounded_to_the_client_budget() {
        let observations = (1..=8)
            .map(|i| {
                obj(vec![
                    ("id", Value::from_t(format!("memory:obs{i}"))),
                    ("content", Value::from_t(format!("Routine output {i}."))),
                    ("confidence", Value::from_t(0.5f64)),
                ])
            })
            .collect::<Vec<_>>();
        let db = Arc::new(ConsolidateDb::new(observations, Vec::new()));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"action":"noise"}"#,
            r#"{"action":"noise"}"#,
            r#"{"action":"noise"}"#,
            r#"{"action":"noise"}"#,
            r#"{"action":"noise"}"#,
        ]));
        let opt = optimizer(db.clone(), ai.clone());
        let checkpoint = CountingCheckpoint::default();

        opt.consolidate_one_shot("ibis", 50, Some(&checkpoint))
            .await
            .expect("one-shot consolidation");

        assert_eq!(MAX_ONE_SHOT_ITEMS, 5);
        assert_eq!(
            checkpoint.items(),
            MAX_ONE_SHOT_ITEMS,
            "the pass must not drain the 8-observation backlog"
        );
        assert_eq!(ai.prompts.lock().unwrap().len(), MAX_ONE_SHOT_ITEMS);
        let calls = db.sql_calls();
        assert!(
            calls.iter().any(|sql| sql.contains("LIMIT 5")),
            "the selection window is capped at 5: {calls:?}"
        );
    }

    /// WQ-12 T0.4: a smaller caller budget is honored and zero never turns
    /// into the loop's "default 20" (a client surface has no default sweep).
    #[tokio::test]
    async fn one_shot_pass_honors_a_smaller_window_and_never_zero() {
        let observations = (1..=4)
            .map(|i| {
                obj(vec![
                    ("id", Value::from_t(format!("memory:obs{i}"))),
                    ("content", Value::from_t(format!("Routine output {i}."))),
                    ("confidence", Value::from_t(0.5f64)),
                ])
            })
            .collect::<Vec<_>>();
        let db = Arc::new(ConsolidateDb::new(observations, Vec::new()));
        let ai = Arc::new(ConsolidateAi::new(vec![
            r#"{"action":"noise"}"#,
            r#"{"action":"noise"}"#,
            r#"{"action":"noise"}"#,
        ]));
        let opt = optimizer(db.clone(), ai.clone());

        let first = CountingCheckpoint::default();
        opt.consolidate_one_shot("ibis", 2, Some(&first))
            .await
            .expect("small one-shot");
        assert_eq!(first.items(), 2);
        assert!(db.sql_calls().iter().any(|sql| sql.contains("LIMIT 2")));

        let second = CountingCheckpoint::default();
        opt.consolidate_one_shot("ibis", 0, Some(&second))
            .await
            .expect("zero-clamped one-shot");
        assert_eq!(
            second.items(),
            1,
            "zero clamps to one, never to the default"
        );
        assert!(db.sql_calls().iter().any(|sql| sql.contains("LIMIT 1")));
    }

    /// WQ-12 T1.1 closure: the fast-path label stored in
    /// `details.capture_priority` drives the selection order, so a bounded
    /// pass drains `fast` rows before older `queued` ones.
    #[tokio::test]
    async fn observation_selection_prioritizes_the_fast_queue() {
        let db = Arc::new(ConsolidateDb::new(Vec::new(), Vec::new()));
        let ai = Arc::new(ConsolidateAi::new(Vec::new()));
        let opt = optimizer(db.clone(), ai);
        opt.consolidate_one_shot("ibis", 1, None)
            .await
            .expect("empty one-shot");
        let calls = db.sql_calls();
        let select = calls
            .iter()
            .find(|sql| sql.contains("kind = 'observation'"))
            .expect("observation selection");
        assert!(
            select
                .contains("IF details.capture_priority = 'fast' THEN 0 ELSE 1 END AS capture_rank"),
            "the selection projects the priority rank: {select}"
        );
        assert!(
            select.contains("ORDER BY capture_rank ASC, created_at ASC"),
            "fast rows must sort before queued rows: {select}"
        );
    }

    /// Scenario:
    /// `TestConsolidateLoopSkipsForeignPersonalDuplicatesAndKeepsPersonalLocalOnly`.
    #[tokio::test]
    async fn consolidate_loop_skips_foreign_personal_duplicates_and_keeps_personal_local_only() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:obs-personal")),
                (
                    "content",
                    Value::from_t("My private note about credentials."),
                ),
                ("embedding", Value::from_t(vec![0.1f64, 0.2])),
                ("owner", Value::from_t("alice")),
                ("visibility", Value::from_t("personal")),
            ])],
            Vec::new(),
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![r#"{"action":"noise"}"#]));
        let opt = optimizer(db.clone(), ai.clone());

        opt.consolidate_loop("repo:⟨repo⟩", 5, None)
            .await
            .expect("ConsolidateLoop failed");
        let hints = ai.route_hints.lock().unwrap().clone();
        assert_eq!(
            hints,
            vec!["local_only:M".to_string()],
            "personal observations must use local_only:M, got {hints:?}"
        );
        let calls = db.sql_calls();
        let joined = calls.join("\n");
        let vars = db.vars_of("kind != 'observation'");
        assert_eq!(vars.len(), 1, "one duplicate lookup: {calls:?}");
        // The owner binds (F-002): value check replaces the `owner = 'alice'
        // interpolation fragment.
        assert!(
            joined.contains("visibility = 'personal'"),
            "personal observation duplicate lookup must be same-owner personal only:\n{joined}"
        );
        assert_eq!(
            vars[0].get("dup_owner").map(var_str).unwrap_or_default(),
            "alice",
            "owner binding: {:?}",
            vars[0].get("dup_owner")
        );
        assert!(
            !joined.contains("visibility = 'team' OR") && !joined.contains("(visibility = 'team'"),
            "personal observation must not pull team candidates:\n{joined}"
        );
    }

    /// Scenario: TestConsolidateLoopTeamObservationDuplicatesAreTeamOnly.
    #[tokio::test]
    async fn consolidate_loop_team_observation_duplicates_are_team_only() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:obs-team")),
                ("content", Value::from_t("Shared finding.")),
                ("embedding", Value::from_t(vec![0.1f64, 0.2])),
                ("owner", Value::from_t("alice")),
                ("visibility", Value::from_t("team")),
            ])],
            Vec::new(),
        ));
        let ai = Arc::new(ConsolidateAi::new(vec![r#"{"action":"noise"}"#]));
        let opt = optimizer(db.clone(), ai.clone());

        opt.consolidate_loop("repo:⟨repo⟩", 5, None)
            .await
            .expect("ConsolidateLoop failed");
        let hints = ai.route_hints.lock().unwrap().clone();
        assert_eq!(
            hints,
            vec!["local:M".to_string()],
            "team observations keep local:M, got {hints:?}"
        );
        let calls = db.sql_calls();
        assert_calls_contain(&calls, &["visibility = 'team'"]);
        assert_calls_missing(&calls, "visibility = 'personal'");
    }

    /// Scenario: TestConsolidateLoopLeavesObservationOnAIFailure.
    #[tokio::test]
    async fn consolidate_loop_leaves_observation_on_ai_failure() {
        let db = Arc::new(ConsolidateDb::new(
            vec![obj(vec![
                ("id", Value::from_t("memory:obs1")),
                ("content", Value::from_t("Keep this raw observation.")),
                ("embedding", Value::from_t(vec![0.1f64])),
            ])],
            Vec::new(),
        ));
        let ai = Arc::new(ConsolidateAi::failing());
        let opt = optimizer(db.clone(), ai);

        opt.consolidate_loop("repo:⟨repo⟩", 10, None)
            .await
            .expect("an item-level AI failure should not fail the loop");
        let calls = db.sql_calls();
        for query in &calls {
            assert!(
                !query.contains("UPDATE memory:obs1") && !query.contains("CREATE memory:"),
                "failed classification must leave the observation untouched: {query}"
            );
        }
    }

    /// F4 §B.5 — project discovery for the daemon-owned loop: distinct
    /// `repo` records still holding current observations; junk/none rows and
    /// non-repo shapes are skipped.
    #[tokio::test]
    async fn pending_observation_projects_lists_distinct_repos() {
        struct ProjectsDb(Vec<Value>);
        #[async_trait]
        impl Executor for ProjectsDb {
            async fn execute(&self, _sql: &str) -> Result<QueryOutcome, ibis_db::DbError> {
                Ok(QueryOutcome::Single(arr(self.0.clone())))
            }
            async fn smart_query(
                &self,
                _sql: &str,
                _vars: Vars,
            ) -> Result<QueryOutcome, ibis_db::DbError> {
                Ok(QueryOutcome::Single(Value::None))
            }
        }
        let db = Arc::new(ProjectsDb(vec![
            obj(vec![(
                "project",
                Value::RecordId(RecordId::new("repo", "alpha")),
            )]),
            obj(vec![(
                "project",
                Value::RecordId(RecordId::new("repo", "beta")),
            )]),
            obj(vec![("project", Value::None)]),
            obj(vec![(
                "project",
                Value::RecordId(RecordId::new("issue", "42")),
            )]),
        ]));
        let opt = Optimizer::new(Some(db as Arc<dyn Executor>), None, None);

        let projects = opt
            .pending_observation_projects()
            .await
            .expect("project discovery");
        assert_eq!(
            projects,
            vec!["repo:alpha".to_string(), "repo:beta".to_string()]
        );
    }

    /// The discovery surfaces store failures instead of silently returning
    /// an empty list (the daemon loop logs and retries on the next tick).
    #[tokio::test]
    async fn pending_observation_projects_propagates_db_errors() {
        struct FailingDb;
        #[async_trait]
        impl Executor for FailingDb {
            async fn execute(&self, _sql: &str) -> Result<QueryOutcome, ibis_db::DbError> {
                Err(ibis_db::DbError::query(
                    "connection lost",
                    "SELECT",
                    std::time::Duration::from_millis(1),
                ))
            }
            async fn smart_query(
                &self,
                _sql: &str,
                _vars: Vars,
            ) -> Result<QueryOutcome, ibis_db::DbError> {
                Err(ibis_db::DbError::NotInitialized)
            }
        }
        let opt = Optimizer::new(Some(Arc::new(FailingDb) as Arc<dyn Executor>), None, None);
        assert!(opt.pending_observation_projects().await.is_err());
    }

    /// `parseConsolidationDecision behavior: fence trimming, action/kind
    /// validation, confidence clamping and valid_until validation.
    #[test]
    fn parse_decision_matrix() {
        let fenced = parse_consolidation_decision(
            "```json\n{\"action\":\"create\",\"kind\":\"FIX\",\"content\":\"c\",\"confidence\":2.5}\n```",
        )
        .expect("fenced");
        assert_eq!(fenced.action, "create");
        assert_eq!(fenced.kind, "fix");
        assert_eq!(fenced.confidence, 0.6, "out-of-range confidence clamps");

        let noise = parse_consolidation_decision("{\"action\":\"noise\"}").expect("noise");
        assert_eq!(noise.action, "noise");

        assert!(
            parse_consolidation_decision("{\"action\":\"destroy\"}").is_err(),
            "unknown action rejected"
        );
        assert!(
            parse_consolidation_decision(
                "{\"action\":\"create\",\"kind\":\"secret\",\"content\":\"c\"}"
            )
            .is_err(),
            "unknown kind rejected"
        );
        assert!(
            parse_consolidation_decision("{\"action\":\"create\",\"kind\":\"fix\"}").is_err(),
            "empty content rejected"
        );
        assert!(
            parse_consolidation_decision(
                "{\"action\":\"create\",\"kind\":\"fix\",\"content\":\"c\",\"valid_until\":\"yesterday\"}"
            )
            .is_err(),
            "invalid valid_until rejected"
        );

        // C7: details ride through the parser; absence stays null.
        let with_details = parse_consolidation_decision(
            "{\"action\":\"create\",\"kind\":\"decision\",\"content\":\"c\",\"details\":{\"scope\":\"billing\",\"alternatives\":[\"cache\"]}}",
        )
        .expect("details parse");
        assert_eq!(
            with_details.details,
            serde_json::json!({"scope": "billing", "alternatives": ["cache"]})
        );
        let without_details = parse_consolidation_decision(
            "{\"action\":\"create\",\"kind\":\"decision\",\"content\":\"c\"}",
        )
        .expect("no details");
        assert!(without_details.details.is_null());
    }
}

/// D13 prompt stability: two invocations with different contexts must share
/// the byte-identical instruction prefix, and the return-schema instruction
/// stays the final line of the prompt.
#[cfg(test)]
mod prompt_stability_tests {
    use super::*;

    #[test]
    fn distill_prompt_prefix_is_byte_stable_and_schema_last() {
        let a = build_distill_prompt(
            "obs A",
            r#"[{"id":"memory:mem_a","kind":"fact","title":"t","content":"c","score":0.9}]"#,
        );
        let b = build_distill_prompt("obs B — entirely different and much longer", "[]");
        assert_eq!(&a[..DISTILL_INSTRUCTIONS.len()], DISTILL_INSTRUCTIONS);
        assert_eq!(&b[..DISTILL_INSTRUCTIONS.len()], DISTILL_INSTRUCTIONS);
        assert_ne!(a, b);
        // The return-schema instruction is the trailing (query-adjacent) part.
        assert!(a.ends_with(r#""merge_with":"","valid_until":"","details":{}}"#));
        assert!(b.ends_with(r#""merge_with":"","valid_until":"","details":{}}"#));
    }

    #[test]
    fn reflection_prompt_prefix_is_byte_stable_and_has_the_sections() {
        let cluster = ReflectionCluster {
            cluster_id: "memory_cluster:⟨a⟩".into(),
            repo_id: "repo:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩".into(),
            project: "ibis".into(),
            scope: "team".into(),
            anchor_kind: "memory".into(),
            anchor_key: "memory:ibis:team:crates:decision".into(),
            anchor: "crates".into(),
            kind: "decision".into(),
            surprise_mean: 0.42,
            momentum_acc: 0.81,
            member_count: 12,
            cooldown_secs: 600,
        };
        let other = ReflectionCluster {
            cluster_id: "memory_cluster:⟨b⟩".into(),
            anchor_key: "memory:ibis:team:auth:fix".into(),
            anchor: "auth".into(),
            kind: "fix".into(),
            surprise_mean: 0.11,
            momentum_acc: 0.22,
            member_count: 3,
            ..cluster.clone()
        };
        let a = build_reflection_prompt(&cluster, &[], None, "[]");
        let b = build_reflection_prompt(&other, &[], None, "[]");
        assert_eq!(&a[..REFLECTION_INSTRUCTIONS.len()], REFLECTION_INSTRUCTIONS);
        assert_eq!(&b[..REFLECTION_INSTRUCTIONS.len()], REFLECTION_INSTRUCTIONS);
        assert!(a.contains("SURPRISE: mean=0.420 momentum=0.810 events=12"));
        assert!(a.contains("INVARIANT: none"));
        assert_ne!(a, b);
        assert!(a.ends_with(r#""invariant_status":"violated|holds|obsolete|none","details":{}}"#));
    }
}
