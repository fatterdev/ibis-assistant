//! The memory ingest hook and the reflection queue (WQ-9 `T2.4`).
//!
//! This module is the bridge between a memory write and the dynamics state:
//! it resolves the hierarchical cluster key, loads the slow invariants for the
//! top-down comparison, runs the T2.2/T2.3 pure pipeline and (in enforce mode)
//! persists the cluster through the T1.3 repository. It **never** writes the
//! memory row itself and never fails the memory write: the caller treats a
//! dynamics error as a warning.
//!
//! # Rollout
//!
//! | `memory.dynamics` | behavior |
//! |---|---|
//! | `enabled=false` or `ingest.enabled=false` | no read, no write (`None`) |
//! | `mode=shadow` | compute + `dynamics_shadow` log, no DB write, no task |
//! | `mode=enforce` | persist the cluster; a reflection gate claims the
//!   cooldown and the caller may enqueue the `memory_reflect` task |
//!
//! The cooldown claim is one atomic `UPDATE … WHERE last_reflection_at = NONE
//! OR last_reflection_at < time::now() - <cooldown>s RETURN AFTER`: two
//! concurrent events can both see the gate, but only one wins the claim, so a
//! cluster never queues two reflection tasks for the same window.
//!
//! # What stays out
//!
//! The `memory_reflect` task execution (priority, prompt, lease) is T2.5; this
//! task only enqueues it. The cluster write is one `UPSERT` per event: the
//! write-amplification batching of `AccessAndSynapseBuffer` is T3.3, so the
//! T1.3 p95 cliff (K=16/dim=768) remains open by design.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use ibis_db::executor::{Executor, Vars};
use ibis_db::ids::is_safe_record_id;
use ibis_db::value::{Datetime, Value};

use crate::error::{Result, SearchError};
use crate::memory::dynamics::access::AccessAndSynapseBuffer;
use crate::memory::dynamics::momentum::{
    self, InvariantView, TouchedAnchor, MAX_TOP_DOWN_INVARIANTS,
};
use crate::memory::dynamics::repo::{load_cluster, mutate_cluster, ClusterKey, ClusterState};
use crate::memory::dynamics::surprise::{
    resolve_cluster_key, update_fast_weights_with_momentum, ClusterEvent, ClusterHints,
    FastWeightsMomentumOutcome, TicketSignal,
};
use crate::memory::dynamics::DynamicsSettings;
use crate::rows;

/// Table holding the slow invariants the top-down comparison reads.
pub const MEMORY_TABLE: &str = "memory";
/// Upper bound of slow invariants loaded for one event (the pure comparison
/// caps to [`MAX_TOP_DOWN_INVARIANTS`] after scoring).
pub const MAX_INVARIANTS_LOADED: usize = 32;
/// Upper bound of `derived_from` anchors loaded for those invariants.
pub const MAX_INVARIANT_ANCHORS: usize = 256;
/// Upper bound of cluster states the shadow rollout accumulates in memory
/// (shadow never writes the database, so it needs its own state to produce a
/// meaningful surprise sequence; exceeding the cap clears the cache).
pub const MAX_SHADOW_CLUSTERS: usize = 1_024;

/// Process-local shadow state: `mode=shadow` must compute the same sequence an
/// enforce rollout would, without a single cluster write.
fn shadow_cache() -> &'static Mutex<HashMap<String, ClusterState>> {
    static CACHE: OnceLock<Mutex<HashMap<String, ClusterState>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn shadow_state(id: &str) -> Option<ClusterState> {
    shadow_cache()
        .lock()
        .expect("shadow cache lock")
        .get(id)
        .cloned()
}

fn store_shadow_state(state: ClusterState) {
    let mut cache = shadow_cache().lock().expect("shadow cache lock");
    if cache.len() >= MAX_SHADOW_CLUSTERS && !cache.contains_key(&state.id) {
        cache.clear();
    }
    cache.insert(state.id.clone(), state);
}

/// One memory write as the dynamics pipeline sees it.
#[derive(Debug, Clone)]
pub struct DynamicsEventInput<'a> {
    pub project: &'a str,
    /// `team` | `personal`.
    pub visibility: &'a str,
    pub owner: &'a str,
    pub kind: &'a str,
    pub path: Option<&'a str>,
    pub workstream: Option<&'a str>,
    pub issue: Option<&'a str>,
    pub session_key: Option<&'a str>,
    pub embedding: &'a [f32],
    /// `derived_from` anchors of the new memory (structural conflict input).
    pub derived_from: &'a [String],
    /// `StructuralDiff::score` when the caller has a code diff (memory writes
    /// usually do not; T3.4 supplies it for the memory-side invalidation).
    pub structural: Option<f64>,
    pub ticket: Option<TicketSignal>,
    /// `source=user` bypasses the capture gate (§2.3.4).
    pub source_user: bool,
}

/// What one event produced. Every field is additive: the tool payloads expose
/// `surprise`/`momentum`/`tier` only when the pipeline ran.
#[derive(Debug, Clone, PartialEq)]
pub struct DynamicsEventOutcome {
    /// `memory_cluster:⟨…⟩` — the `memory_reflect` task's cluster id.
    pub cluster_id: String,
    pub anchor_key: String,
    pub anchor_kind: String,
    pub semantic_surprise: f64,
    pub combined_surprise: Option<f64>,
    pub momentum: Option<f64>,
    pub threshold: Option<f64>,
    pub capture: bool,
    /// The momentum gate fired (shadow included).
    pub reflection: bool,
    /// Enforce mode only: the cooldown claim won, so the caller must enqueue.
    pub reflection_queued: bool,
    /// `params.invariant_id` of the `memory_reflect` task when top-down
    /// conditioning produced a conflict.
    pub invariant_id: Option<String>,
    pub allocated_slot: bool,
    /// The memory tier the response advertises (`medium` until T4.1 assigns
    /// per-kind tiers; the cluster itself lives in the fast loop).
    pub tier: &'static str,
}

impl DynamicsEventOutcome {
    /// One-line decision for the shadow log / tracing.
    pub fn decision(&self) -> &'static str {
        if self.reflection_queued {
            "reflect"
        } else if self.reflection {
            "reflect-cooldown"
        } else if self.capture {
            "capture"
        } else {
            "skip"
        }
    }
}

/// Runs the ingest hook for one memory write.
///
/// Returns `Ok(None)` when dynamics is off for the ingest subsystem or the
/// event is not anchored (no project/scope/directory). Database errors are
/// propagated so the caller can log them; the memory write itself is already
/// committed and must not be rolled back.
pub async fn run_event(
    db: &dyn Executor,
    settings: &DynamicsSettings,
    buffer: Option<&AccessAndSynapseBuffer>,
    dim: usize,
    input: &DynamicsEventInput<'_>,
) -> Result<Option<DynamicsEventOutcome>> {
    if !settings.is_active() || !settings.ingest {
        return Ok(None);
    }
    if dim == 0 || input.embedding.len() != dim {
        return Err(SearchError::other(format!(
            "memory dynamics: embedding has {} values, expected {dim}",
            input.embedding.len()
        )));
    }
    let hints = ClusterHints {
        project: input.project.to_string(),
        visibility: input.visibility.to_string(),
        owner: input.owner.to_string(),
        workstream: input.workstream.map(str::to_string),
        issue: input.issue.map(str::to_string),
        path: input.path.map(str::to_string),
        kind: input.kind.to_string(),
        symbol: None,
        session_key: input.session_key.map(str::to_string),
    };
    let Some(key) = resolve_cluster_key(ClusterEvent::Memory, &hints) else {
        return Ok(None);
    };

    // Top-down: slow invariants of the same project+scope only.
    let (invariants, touched) = load_top_down(db, &key, input).await?;
    let conflict = momentum::conflict_score(
        Some(input.embedding),
        &key.scope,
        &invariants,
        &touched,
        MAX_TOP_DOWN_INVARIANTS,
    );

    if settings.is_shadow() {
        // Shadow never writes: it accumulates the cluster state in a bounded
        // process-local cache (or adopts a persisted row if one exists), so
        // the logged sequence is the one enforce would produce.
        let state = match shadow_state(&key.record_id()) {
            Some(state) => state,
            None => load_cluster(db, &key.record_id(), dim)
                .await?
                .unwrap_or_else(|| ClusterState::new(&key.record_id(), &key)),
        };
        let mut shadow = state;
        let outcome = run_pure(&mut shadow, settings, input, conflict.conflict_score)?;
        let reflection = outcome
            .momentum
            .as_ref()
            .is_some_and(|momentum| momentum.reflection);
        let result = to_outcome(
            &key,
            outcome,
            reflection,
            false,
            conflict.invariant_id.clone(),
        );
        store_shadow_state(shadow);
        settings.log_shadow(
            input.project,
            &key.anchor_kind,
            result.combined_surprise.unwrap_or(0.0),
            result.momentum.unwrap_or(0.0),
            result.threshold.unwrap_or(0.0),
            result.decision(),
        );
        return Ok(Some(result));
    }

    if !settings.is_enforce() {
        return Ok(None);
    }

    let cell: Mutex<Option<FastWeightsMomentumOutcome>> = Mutex::new(None);
    let embedding: Vec<f32> = input.embedding.to_vec();
    let structural = input.structural;
    let ticket = input.ticket;
    let source_user = input.source_user;
    let settings_for_closure = settings.clone();
    let cell_ref = &cell;
    let mutate = move |state: &mut ClusterState| {
        let elapsed = elapsed_since(state.last_event_at);
        let outcome = run_pure_with_elapsed(
            state,
            &settings_for_closure,
            &embedding,
            structural,
            ticket.as_ref(),
            conflict.conflict_score,
            elapsed,
            source_user,
        )?;
        // WQ-9 T3.3: only the attended slot is rewritten on the next flush.
        if let Some(index) = outcome.fast.attended_slot {
            state.mark_slot_dirty(index);
        }
        *cell_ref.lock().expect("dynamics outcome lock") = Some(outcome);
        Ok(())
    };
    if let Some(buffer) = buffer {
        buffer.mutate_cluster(db, dim, &key, mutate).await?;
    } else {
        mutate_cluster(db, dim, &key, mutate).await?;
    }
    let outcome = cell
        .into_inner()
        .expect("dynamics outcome lock")
        .ok_or_else(|| {
            SearchError::other("memory dynamics: cluster mutation produced no outcome")
        })?;

    let reflection = outcome
        .momentum
        .as_ref()
        .is_some_and(|momentum| momentum.reflection);
    let reflection_queued = if reflection {
        if let Some(buffer) = buffer {
            buffer
                .claim_reflection(db, dim, &key, settings.reflection.cooldown_secs)
                .await?
        } else {
            claim_reflection_cooldown(db, &key.record_id(), settings.reflection.cooldown_secs)
                .await?
        }
    } else {
        false
    };
    let result = to_outcome(
        &key,
        outcome,
        reflection,
        reflection_queued,
        conflict.invariant_id,
    );
    settings.log_shadow(
        input.project,
        &key.anchor_kind,
        result.combined_surprise.unwrap_or(0.0),
        result.momentum.unwrap_or(0.0),
        result.threshold.unwrap_or(0.0),
        result.decision(),
    );
    Ok(Some(result))
}

/// Runs the pure pipeline against a copy of the state (shadow mode and tests).
fn run_pure(
    state: &mut ClusterState,
    settings: &DynamicsSettings,
    input: &DynamicsEventInput<'_>,
    conflict_score: f64,
) -> Result<FastWeightsMomentumOutcome> {
    run_pure_with_elapsed(
        state,
        settings,
        input.embedding,
        input.structural,
        input.ticket.as_ref(),
        conflict_score,
        elapsed_since(state.last_event_at),
        input.source_user,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_pure_with_elapsed(
    state: &mut ClusterState,
    settings: &DynamicsSettings,
    embedding: &[f32],
    structural: Option<f64>,
    ticket: Option<&TicketSignal>,
    conflict_score: f64,
    elapsed_secs: f64,
    source_user: bool,
) -> Result<FastWeightsMomentumOutcome> {
    update_fast_weights_with_momentum(
        state,
        embedding,
        structural,
        ticket,
        conflict_score,
        elapsed_secs,
        &settings.fast_weights,
        &settings.surprise,
        &settings.momentum,
        &settings.top_down,
        source_user,
    )
}

fn to_outcome(
    key: &ClusterKey,
    outcome: FastWeightsMomentumOutcome,
    reflection: bool,
    reflection_queued: bool,
    invariant_id: Option<String>,
) -> DynamicsEventOutcome {
    DynamicsEventOutcome {
        cluster_id: key.record_id(),
        anchor_key: key.anchor_key.clone(),
        anchor_kind: key.anchor_kind.clone(),
        semantic_surprise: outcome.fast.semantic_surprise,
        combined_surprise: outcome.fast.combined_surprise,
        momentum: outcome
            .momentum
            .as_ref()
            .map(|momentum| momentum.momentum_acc),
        threshold: outcome.fast.threshold,
        capture: outcome.fast.capture,
        reflection,
        reflection_queued,
        invariant_id,
        allocated_slot: outcome.fast.allocated_slot,
        tier: "medium",
    }
}

/// Seconds since the cluster's previous event; `0` for a new cluster or a
/// corrupt/backwards timestamp (the integrator must never see a negative gap).
fn elapsed_since(last: Option<Datetime>) -> f64 {
    let Some(last) = last else {
        return 0.0;
    };
    let elapsed = chrono::Utc::now().signed_duration_since(last.into_inner());
    let seconds = elapsed.num_seconds() as f64;
    if seconds.is_finite() && seconds > 0.0 {
        seconds
    } else {
        0.0
    }
}

/// Atomic cooldown claim: exactly one event per cooldown window wins.
async fn claim_reflection_cooldown(
    db: &dyn Executor,
    cluster_id: &str,
    cooldown_secs: u64,
) -> Result<bool> {
    if !is_safe_record_id(cluster_id) {
        return Err(SearchError::other(format!(
            "memory dynamics: unsafe cluster id {cluster_id:?}"
        )));
    }
    let sql = format!(
        "UPDATE {cluster_id} SET last_reflection_at = time::now() \
         WHERE last_reflection_at = NONE \
            OR last_reflection_at < time::now() - {cooldown_secs}s RETURN AFTER;"
    );
    let outcome = db.smart_query(&sql, Vars::new()).await?;
    Ok(rows::normalize_rows(&outcome).is_some_and(|rows| !rows.is_empty()))
}

/// Loads the active slow invariants of the event's project+scope and the
/// structural anchors the event touches.
async fn load_top_down(
    db: &dyn Executor,
    key: &ClusterKey,
    input: &DynamicsEventInput<'_>,
) -> Result<(Vec<InvariantView>, Vec<TouchedAnchor>)> {
    // WQ-13 B6: the slow invariants are read by the **assigned** repo id
    // carried on the key, never by a name-derived one.
    if key.repo_id.trim().is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let repo_id = key.repo_id.as_str();
    let scope_filter = if key.scope == "team" {
        "visibility = 'team'".to_string()
    } else {
        "visibility = 'personal' AND owner = $owner".to_string()
    };
    let sql = format!(
        "SELECT id, embedding, structural_state FROM {MEMORY_TABLE} \
         WHERE project = {repo_id} AND memory_tier = 'slow' AND status = 'current' \
           AND {scope_filter} \
         ORDER BY updated_at DESC LIMIT {MAX_INVARIANTS_LOADED};"
    );
    let mut vars = Vars::new();
    vars.insert("owner".into(), Value::from_t(input.owner));
    let outcome = db.smart_query(&sql, vars).await?;
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    let objects = rows::object_rows(&values);
    if objects.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let ids: Vec<String> = objects
        .iter()
        .map(|row| rows::record_id(rows::field(row, "id")))
        .filter(|id| is_safe_record_id(id))
        .collect();
    let mut anchors_by_invariant: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    if !ids.is_empty() {
        let anchor_sql = format!(
            "SELECT in, out FROM derived_from WHERE in IN [{}] LIMIT {MAX_INVARIANT_ANCHORS};",
            ids.join(", ")
        );
        let anchor_outcome = db.smart_query(&anchor_sql, Vars::new()).await?;
        let anchor_values = rows::normalize_rows(&anchor_outcome).unwrap_or_default();
        for row in rows::object_rows(&anchor_values) {
            let invariant = rows::record_id(rows::field(row, "in"));
            let anchor = rows::record_id(rows::field(row, "out"));
            if invariant.is_empty() || anchor.is_empty() {
                continue;
            }
            anchors_by_invariant
                .entry(invariant)
                .or_default()
                .push(anchor);
        }
    }

    let event_anchors: std::collections::BTreeSet<String> = input
        .derived_from
        .iter()
        .map(|anchor| anchor.trim().to_string())
        .filter(|anchor| !anchor.is_empty())
        .collect();
    let mut invariants = Vec::with_capacity(objects.len());
    let mut touched: Vec<TouchedAnchor> = Vec::new();
    for row in objects {
        let id = rows::record_id(rows::field(row, "id"));
        let state = rows::scalar_string(rows::field(row, "structural_state"));
        let anchors = anchors_by_invariant.remove(&id).unwrap_or_default();
        if matches!(state.trim().to_lowercase().as_str(), "changed" | "deleted") {
            for anchor in &anchors {
                if event_anchors.contains(anchor) {
                    touched.push(TouchedAnchor {
                        id: anchor.clone(),
                        structural_state: state.clone(),
                    });
                }
            }
        }
        invariants.push(InvariantView {
            id,
            scope: key.scope.clone(),
            embedding: embedding_of(rows::field(row, "embedding")),
            anchors: anchors
                .into_iter()
                .map(|anchor| (anchor, state.clone()))
                .collect(),
        });
    }
    Ok((invariants, touched))
}

/// Decodes an `array<f16>` embedding projection; `None` for absent/empty/
/// non-finite values (the invariant then contributes no semantic conflict).
fn embedding_of(value: &Value) -> Option<Vec<f32>> {
    let Value::Array(items) = value else {
        return None;
    };
    let mut embedding = Vec::with_capacity(items.len());
    for item in items {
        let value = rows::numeric_float_opt(item)? as f32;
        if !value.is_finite() {
            return None;
        }
        embedding.push(value);
    }
    (!embedding.is_empty()).then_some(embedding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::dynamics::DynamicsSettings;

    fn input() -> DynamicsEventInput<'static> {
        DynamicsEventInput {
            project: "ibis",
            visibility: "team",
            owner: "",
            kind: "decision",
            path: Some("crates/ibis-search/src/lib.rs"),
            workstream: None,
            issue: None,
            session_key: Some("sess-1"),
            embedding: &[],
            derived_from: &[],
            structural: None,
            ticket: None,
            source_user: false,
        }
    }

    #[test]
    fn the_gate_is_inert_by_default_without_the_ingest_subsystem() {
        let settings = DynamicsSettings::default();
        // WQ-12 T0.1: master flag on in shadow, but the ingest subsystem is
        // off, so the hook stays a no-op.
        assert!(settings.is_active());
        assert!(settings.is_shadow());
        assert!(!settings.ingest);
    }

    #[test]
    fn elapsed_never_goes_negative() {
        assert_eq!(elapsed_since(None), 0.0);
        let past = Datetime::from(chrono::Utc::now() - chrono::Duration::hours(2));
        let elapsed = elapsed_since(Some(past));
        assert!((elapsed - 7200.0).abs() < 5.0, "{elapsed}");
        let future = Datetime::from(chrono::Utc::now() + chrono::Duration::hours(2));
        assert_eq!(elapsed_since(Some(future)), 0.0);
    }

    #[test]
    fn outcome_decision_names_the_rollout_state() {
        let key = ClusterKey::new("ibis", "team", "memory", "memory:ibis:team:crates:decision");
        let settings = DynamicsSettings::default();
        let mut state = ClusterState::new(&key.record_id(), &key);
        let outcome = run_pure(
            &mut state,
            &settings,
            &DynamicsEventInput {
                embedding: &[1.0, 0.0, 0.0],
                ..input()
            },
            0.0,
        )
        .expect("seed");
        let result = to_outcome(&key, outcome, false, false, None);
        assert_eq!(result.decision(), "capture");
        assert_eq!(result.tier, "medium");
        assert_eq!(result.cluster_id, key.record_id());
        assert!(result.anchor_key.starts_with("memory:ibis:team:"));
    }

    #[test]
    fn unanchored_events_are_skipped_before_any_query() {
        // The gate is off by default, so an unanchored event returns before
        // any statement reaches the database.
        let settings = DynamicsSettings::default();
        let input = DynamicsEventInput {
            project: "",
            ..input()
        };
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        struct NeverUsed;
        #[async_trait::async_trait]
        impl Executor for NeverUsed {
            async fn execute(
                &self,
                _sql: &str,
            ) -> std::result::Result<ibis_db::executor::QueryOutcome, ibis_db::DbError>
            {
                panic!("no query may run while the ingest gate is off");
            }
            async fn smart_query(
                &self,
                _sql: &str,
                _vars: Vars,
            ) -> std::result::Result<ibis_db::executor::QueryOutcome, ibis_db::DbError>
            {
                panic!("no query may run while the ingest gate is off");
            }
        }
        let outcome = runtime
            .block_on(run_event(&NeverUsed, &settings, None, 3, &input))
            .expect("gate");
        assert!(outcome.is_none());
    }

    #[test]
    fn embedding_projection_rejects_absent_and_non_finite_values() {
        assert_eq!(embedding_of(&Value::None), None);
        assert_eq!(
            embedding_of(&Value::from_t(vec![Value::from_t(0.5f64)])),
            Some(vec![0.5])
        );
        assert_eq!(embedding_of(&Value::from_t(Vec::<Value>::new())), None);
        assert_eq!(embedding_of(&Value::from_t(vec![Value::from_t("x")])), None);
    }
}
