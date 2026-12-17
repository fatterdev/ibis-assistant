//! `ibis eval dynamics` — deterministic WQ-9 evaluation over the pure
//! dynamics algorithms.
//!
//! The runner is offline by design: it feeds the same pure functions the
//! production paths use (`update_fast_weights`, `update_momentum`,
//! `effective_weight`/`sweep_step`, `decayed_weight`/`synaptic_boost`,
//! `conflict_score`, `promotion_decision`, `apply_memory_budget`) and checks
//! the spec gates:
//!
//! - non-collapse: mean pairwise `|cos|` of the fast-weight slots `< 0.5`;
//! - directional burst: the momentum integrator reaches the reflection gate,
//!   while a weak stream never does;
//! - amnesia `0` on pinned/slow; unexpected medium stale `0`; decay regret `0`
//!   (the spec bound is `< 2%`, the golden dataset must stay at `0`);
//! - synapse: a saturated glial trace is nearly immune and spreading boosts;
//! - top-down: a conflicting invariant scores high;
//! - promotion: medium → slow acceptance per candidate (anchors arm, glial
//!   arm, inclusive boundaries) with pinned/slow/archived/confidence/residual
//!   guards;
//! - token savings `>= 15%` from the payload budget.
//!
//! The clock is a fixed epoch ([`eval_now`]) and every case derives its
//! anchors from it, so the report is reproducible: no DB, no LLM, no wall
//! clock.

use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use ibis_db::tables::{MemoryTier, SynapseState};
use ibis_db::value::Datetime;
use ibis_search::memory::dynamics::momentum::{
    conflict_score, update_momentum, InvariantView, TouchedAnchor,
};
use ibis_search::memory::dynamics::repo::{ClusterKey, ClusterState, SpreadingEdge};
use ibis_search::memory::dynamics::retrieval::synaptic_boost;
use ibis_search::memory::dynamics::surprise::update_fast_weights;
use ibis_search::memory::dynamics::synapse::{coactivated, decayed_weight, trace_of};
use ibis_search::memory::dynamics::{
    default_decay_rate, effective_weight, invar_score, promotion_decision, sweep_step,
    DynamicsSettings, InvarInput, SweepNode,
};
use ibis_search::memory::payload::{apply_memory_budget, estimate_memory_tokens};
use ibis_search::memory::{Memory, MemoryDynamics};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Dataset
// ---------------------------------------------------------------------------

/// Fixed evaluation epoch. Every case derives its timestamps from this value,
/// so two runs produce the same report on any machine (no wall clock).
fn eval_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .expect("fixed eval epoch is valid RFC 3339")
        .with_timezone(&Utc)
}

fn default_version() -> String {
    "1".to_string()
}

fn default_dim() -> usize {
    8
}

fn default_slots() -> usize {
    16
}

fn default_events() -> usize {
    400
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicsEvalDataset {
    #[serde(default = "default_version")]
    pub version: String,
    pub cases: Vec<DynamicsEvalCase>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicsEvalCase {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub note: String,
    #[serde(default = "default_events")]
    pub events: usize,
    #[serde(default = "default_dim")]
    pub dim: usize,
    #[serde(default = "default_slots")]
    pub slots: usize,
    #[serde(default)]
    pub topics: Vec<Vec<f64>>,
    #[serde(default = "default_noise")]
    pub noise: f64,
    #[serde(default)]
    pub gradient: Vec<f64>,
    #[serde(default = "default_surprise")]
    pub surprise: f64,
    #[serde(default = "default_true")]
    pub expect_reflection: bool,
    #[serde(default)]
    pub max_mean_pairwise_cos: f64,
    #[serde(default)]
    pub min_momentum: f64,
    #[serde(default)]
    pub memories: Vec<DecayEvalMemory>,
    #[serde(default)]
    pub edges: Vec<SynapseEvalEdge>,
    #[serde(default)]
    pub invariant: Vec<f64>,
    #[serde(default)]
    pub event: Vec<f64>,
    #[serde(default)]
    pub structural_broken: bool,
    #[serde(default)]
    pub min_conflict: f64,
    #[serde(default)]
    pub candidates: Vec<PromotionEvalCandidate>,
    #[serde(default)]
    pub budget: usize,
    #[serde(default)]
    pub count: usize,
    #[serde(default)]
    pub content_repeat: usize,
}

fn default_noise() -> f64 {
    0.05
}

fn default_surprise() -> f64 {
    0.8
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecayEvalMemory {
    pub id: String,
    pub tier: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub age_days: i64,
    #[serde(default = "default_valid")]
    pub structural: String,
    #[serde(default)]
    pub access_count: i64,
    /// `true` when this row is expected to go stale (the medium decay
    /// measurement); an unexpected medium stale counts as amnesia.
    #[serde(default)]
    pub expected_stale: bool,
}

fn default_valid() -> String {
    "valid".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SynapseEvalEdge {
    #[serde(default = "default_weight")]
    pub weight: f64,
    #[serde(default)]
    pub glial: f64,
    #[serde(default)]
    pub days: f64,
}

fn default_weight() -> f64 {
    1.0
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PromotionEvalCandidate {
    pub id: String,
    pub kind: String,
    #[serde(default = "default_medium")]
    pub tier: String,
    #[serde(default = "default_current")]
    pub status: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub sessions: usize,
    #[serde(default)]
    pub anchors: usize,
    #[serde(default)]
    pub access_count: usize,
    #[serde(default)]
    pub glial: f64,
    #[serde(default)]
    pub residual_surprise: f64,
    #[serde(default)]
    pub confidence: f64,
    pub expected: bool,
}

fn default_medium() -> String {
    "medium".to_string()
}

fn default_current() -> String {
    "current".to_string()
}

pub fn load_dataset(path: impl AsRef<Path>) -> Result<DynamicsEvalDataset, String> {
    let path = path.as_ref();
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let dataset: DynamicsEvalDataset =
        serde_yaml::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
    if dataset.cases.is_empty() {
        return Err(format!("{}: dataset has no cases", path.display()));
    }
    Ok(dataset)
}

// ---------------------------------------------------------------------------
// Report
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DynamicsCaseResult {
    pub id: String,
    pub kind: String,
    pub ok: bool,
    pub failures: Vec<String>,
    pub metrics: serde_json::Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DynamicsEvalAggregate {
    pub cases: usize,
    pub passed: usize,
    pub failed: usize,
    pub multi_topic_cases: usize,
    pub decay_cases: usize,
    pub burst_cases: usize,
    pub synapse_cases: usize,
    pub top_down_cases: usize,
    pub promotion_cases: usize,
    pub budget_cases: usize,
    /// Important (pinned/slow) memories examined by the decay cases.
    pub important: usize,
    /// Important memories that decayed into amnesia.
    pub amnesia: usize,
    /// Fraction of important memories that decayed into amnesia.
    pub amnesia_rate: f64,
    /// Unpinned medium memories examined by the decay cases.
    pub medium_checked: usize,
    /// Unpinned medium memories that went stale unexpectedly.
    pub medium_unexpected: usize,
    /// Fraction of unexpected medium stales among medium rows.
    pub medium_amnesia_rate: f64,
    /// Important/non-important effective-weight inversions (guard).
    pub regret_inversions: usize,
    pub regret_pairs: usize,
    pub regret: f64,
    /// Best token saving across the budget cases (`1 - budgeted/full`).
    pub token_savings: f64,
    /// Largest mean pairwise `|cos|` across the multi-topic cases.
    pub non_collapse_max_cos: f64,
    /// Every burst case that expects reflection reached the gate.
    pub reflection_gate: bool,
    /// Burst cases that require reflection (the gate must not be vacuous).
    pub reflection_cases: usize,
    pub promotion_checks: usize,
    pub promotion_matched: usize,
    pub promotion_failures: usize,
    pub promoted: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DynamicsEvalReport {
    pub dataset: String,
    pub version: String,
    pub cases: Vec<DynamicsCaseResult>,
    pub aggregate: DynamicsEvalAggregate,
}

impl DynamicsEvalReport {
    /// Gate matrix: every case green, every case kind present, amnesia `0`,
    /// unexpected medium stale `0`, decay regret `0`, promotion acceptance
    /// exact, token savings `>= 15%`, non-collapse `< 0.5` and the reflection
    /// gate met.
    pub fn gate_failures(&self) -> Vec<String> {
        let a = &self.aggregate;
        let mut failures = Vec::new();
        if a.failed > 0 {
            failures.push(format!("{} case(s) failed", a.failed));
        }
        let kinds = [
            ("multi_topic", a.multi_topic_cases),
            ("decay", a.decay_cases),
            ("burst", a.burst_cases),
            ("synapse", a.synapse_cases),
            ("top_down", a.top_down_cases),
            ("promotion", a.promotion_cases),
            ("budget", a.budget_cases),
        ];
        for (kind, count) in kinds {
            if count == 0 {
                failures.push(format!("dataset has no {kind} case"));
            }
        }
        if a.amnesia > 0 {
            failures.push(format!(
                "amnesia {}/{} important rows",
                a.amnesia, a.important
            ));
        }
        if a.medium_unexpected > 0 {
            failures.push(format!(
                "unexpected medium stale {}/{}",
                a.medium_unexpected, a.medium_checked
            ));
        }
        if a.regret_inversions > 0 {
            failures.push(format!(
                "decay regret guard: {} inversion(s) of {}",
                a.regret_inversions, a.regret_pairs
            ));
        }
        if a.promotion_checks == 0 {
            failures.push("dataset has no promotion candidate".to_string());
        } else if a.promotion_failures > 0 {
            failures.push(format!(
                "promotion acceptance: {} failure(s) of {}",
                a.promotion_failures, a.promotion_checks
            ));
        }
        if a.token_savings < 0.15 {
            failures.push(format!("token savings {:.3} < 0.15", a.token_savings));
        }
        if a.non_collapse_max_cos >= 0.5 {
            failures.push(format!(
                "non-collapse: max mean pairwise |cos| {:.4} >= 0.5",
                a.non_collapse_max_cos
            ));
        }
        if !a.reflection_gate {
            failures.push("reflection gate not reached".to_string());
        }
        if a.reflection_cases == 0 {
            failures.push("dataset has no expected-reflection burst case".to_string());
        }
        failures
    }

    pub fn gates_ok(&self) -> bool {
        self.gate_failures().is_empty()
    }
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct DynamicsEvalRunner {
    settings: DynamicsSettings,
}

#[derive(Debug, Clone, Copy, Default)]
struct DecayStats {
    important: usize,
    amnesia: usize,
    regret_inversions: usize,
    regret_pairs: usize,
    medium_checked: usize,
    medium_unexpected: usize,
}

#[derive(Debug, Clone, Copy, Default)]
struct PromotionStats {
    checks: usize,
    matched: usize,
    promoted: usize,
}

impl DynamicsEvalRunner {
    pub fn new(settings: DynamicsSettings) -> Self {
        Self { settings }
    }

    pub fn run(&self, dataset: &DynamicsEvalDataset) -> DynamicsEvalReport {
        let mut results = Vec::with_capacity(dataset.cases.len());
        let mut amnesia_violations = 0usize;
        let mut important = 0usize;
        let mut regret_inversions = 0usize;
        let mut regret_pairs = 0usize;
        let mut medium_checked = 0usize;
        let mut medium_unexpected = 0usize;
        let mut token_savings: f64 = 0.0;
        let mut max_cos: f64 = 0.0;
        let mut reflection_gate = true;
        let mut reflection_cases = 0usize;
        let mut multi_topic_cases = 0usize;
        let mut decay_cases = 0usize;
        let mut burst_cases = 0usize;
        let mut synapse_cases = 0usize;
        let mut top_down_cases = 0usize;
        let mut promotion_cases = 0usize;
        let mut budget_cases = 0usize;
        let mut promotion_checks = 0usize;
        let mut promotion_matched = 0usize;
        let mut promoted = 0usize;

        for case in &dataset.cases {
            let result = match case.kind.as_str() {
                "multi_topic" => {
                    multi_topic_cases += 1;
                    self.run_multi_topic(case).0
                }
                "burst" => {
                    burst_cases += 1;
                    let (result, fired) = self.run_burst(case);
                    // A case that explicitly expects no reflection must not
                    // weaken the gate for the cases that do.
                    if case.expect_reflection {
                        reflection_cases += 1;
                        reflection_gate &= fired;
                    }
                    result
                }
                "decay" => {
                    decay_cases += 1;
                    let (result, stats) = self.run_decay(case);
                    amnesia_violations += stats.amnesia;
                    important += stats.important;
                    regret_inversions += stats.regret_inversions;
                    regret_pairs += stats.regret_pairs;
                    medium_checked += stats.medium_checked;
                    medium_unexpected += stats.medium_unexpected;
                    result
                }
                "synapse" => {
                    synapse_cases += 1;
                    self.run_synapse(case).0
                }
                "top_down" => {
                    top_down_cases += 1;
                    self.run_top_down(case).0
                }
                "promotion" => {
                    promotion_cases += 1;
                    let (result, stats) = self.run_promotion(case);
                    promotion_checks += stats.checks;
                    promotion_matched += stats.matched;
                    promoted += stats.promoted;
                    result
                }
                "budget" => {
                    budget_cases += 1;
                    let (result, savings) = self.run_budget(case);
                    token_savings = token_savings.max(savings);
                    result
                }
                other => DynamicsCaseResult {
                    id: case.id.clone(),
                    kind: other.to_string(),
                    ok: false,
                    failures: vec![format!("unknown case kind {other:?}")],
                    metrics: serde_json::Value::Null,
                },
            };
            if case.kind == "multi_topic" {
                if let Some(cos) = result
                    .metrics
                    .get("max_mean_pairwise_cos")
                    .and_then(serde_json::Value::as_f64)
                {
                    max_cos = max_cos.max(cos);
                }
            }
            results.push(result);
        }

        let cases = results.len();
        let passed = results.iter().filter(|case| case.ok).count();
        let aggregate = DynamicsEvalAggregate {
            cases,
            passed,
            failed: cases.saturating_sub(passed),
            multi_topic_cases,
            decay_cases,
            burst_cases,
            synapse_cases,
            top_down_cases,
            promotion_cases,
            budget_cases,
            important,
            amnesia: amnesia_violations,
            amnesia_rate: if important == 0 {
                0.0
            } else {
                amnesia_violations as f64 / important as f64
            },
            medium_checked,
            medium_unexpected,
            medium_amnesia_rate: if medium_checked == 0 {
                0.0
            } else {
                medium_unexpected as f64 / medium_checked as f64
            },
            regret_inversions,
            regret_pairs,
            regret: if regret_pairs == 0 {
                0.0
            } else {
                regret_inversions as f64 / regret_pairs as f64
            },
            token_savings,
            non_collapse_max_cos: max_cos,
            reflection_gate: burst_cases > 0 && reflection_gate,
            reflection_cases,
            promotion_checks,
            promotion_matched,
            promotion_failures: promotion_checks.saturating_sub(promotion_matched),
            promoted,
        };
        DynamicsEvalReport {
            dataset: String::new(),
            version: dataset.version.clone(),
            cases: results,
            aggregate,
        }
    }

    fn run_multi_topic(&self, case: &DynamicsEvalCase) -> (DynamicsCaseResult, serde_json::Value) {
        let mut failures = Vec::new();
        if case.topics.len() < 2 {
            failures.push("multi_topic needs at least two topics".to_string());
            return (
                DynamicsCaseResult {
                    id: case.id.clone(),
                    kind: case.kind.clone(),
                    ok: false,
                    failures,
                    metrics: serde_json::json!({}),
                },
                serde_json::json!({ "max_mean_pairwise_cos": 0.0 }),
            );
        }
        let key = ClusterKey::new("golden", "team", "memory", format!("eval:{}", case.id));
        let mut state = ClusterState::new(&key.record_id(), &key);
        let mut fast = self.settings.fast_weights.clone();
        if case.slots > 0 {
            fast.slots = case.slots;
        }
        if case.dim > 0 && case.topics.iter().any(|topic| topic.len() != case.dim) {
            failures.push(format!(
                "topic dimension mismatch: expected {}, got {:?}",
                case.dim,
                case.topics.iter().map(Vec::len).collect::<Vec<_>>()
            ));
        }
        let mut surprises = Vec::new();
        for index in 0..case.events {
            let topic = &case.topics[index % case.topics.len().max(1)];
            let mut embedding: Vec<f32> = topic.iter().map(|value| *value as f32).collect();
            // Deterministic perturbation: the real stream is never exactly
            // orthogonal, and a noise-free two-vector stream is too easy.
            if !embedding.is_empty() && case.noise > 0.0 {
                let sign = if index % 2 == 0 { 1.0 } else { -1.0 };
                let last = embedding.len() - 1;
                embedding[last] += (sign * case.noise) as f32;
            }
            match update_fast_weights(
                &mut state,
                &embedding,
                None,
                None,
                &fast,
                &self.settings.surprise,
                None,
                false,
            ) {
                Ok(outcome) => surprises.push(outcome.combined_surprise.unwrap_or(0.0)),
                Err(err) => {
                    failures.push(format!("event {index}: {err}"));
                    break;
                }
            }
        }
        if state.slots.len() < 2 {
            failures.push(format!(
                "expected at least two slots, got {}",
                state.slots.len()
            ));
        }
        let max_cos = mean_pairwise_cos(&state.slots);
        if case.max_mean_pairwise_cos > 0.0 && max_cos > case.max_mean_pairwise_cos {
            failures.push(format!(
                "slot collapse: mean pairwise |cos| {max_cos:.4} > {:.4}",
                case.max_mean_pairwise_cos
            ));
        }
        if surprises.len() >= 40 {
            let head = mean(&surprises[..20]);
            let tail = mean(&surprises[surprises.len() - 20..]);
            if tail >= head {
                failures.push(format!(
                    "surprise did not fall: head {head:.4} tail {tail:.4}"
                ));
            }
        }
        (
            DynamicsCaseResult {
                id: case.id.clone(),
                kind: case.kind.clone(),
                ok: failures.is_empty(),
                failures,
                metrics: serde_json::json!({
                    "slots": state.slots.len(),
                    "max_mean_pairwise_cos": max_cos,
                }),
            },
            serde_json::json!({ "max_mean_pairwise_cos": max_cos }),
        )
    }

    fn run_burst(&self, case: &DynamicsEvalCase) -> (DynamicsCaseResult, bool) {
        let mut failures = Vec::new();
        let key = ClusterKey::new("golden", "team", "memory", format!("eval:{}", case.id));
        let mut state = ClusterState::new(&key.record_id(), &key);
        let gradient: Vec<f64> = if case.gradient.is_empty() {
            vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        } else {
            case.gradient.clone()
        };
        let mut fired = false;
        let mut max_momentum: f64 = 0.0;
        let min_momentum = if case.min_momentum > 0.0 {
            case.min_momentum
        } else {
            self.settings.momentum.reflection_hard_threshold
        };
        for _ in 0..case.events {
            match update_momentum(
                &mut state,
                &gradient,
                case.surprise.clamp(0.0, 0.89),
                0.0,
                0.0,
                0.55,
                &self.settings.momentum,
                &self.settings.top_down,
            ) {
                Ok(outcome) => {
                    max_momentum = max_momentum.max(outcome.momentum_acc);
                    if outcome.reflection || outcome.momentum_acc >= min_momentum {
                        fired = true;
                    }
                }
                Err(err) => {
                    failures.push(format!("momentum: {err}"));
                    break;
                }
            }
        }
        if case.expect_reflection && !fired {
            failures.push("the directional burst never reached the reflection gate".to_string());
        }
        if !case.expect_reflection && fired {
            failures.push(format!(
                "a weak stream triggered reflection (max momentum {max_momentum:.4})"
            ));
        }
        let ok = failures.is_empty();
        (
            DynamicsCaseResult {
                id: case.id.clone(),
                kind: case.kind.clone(),
                ok,
                failures,
                metrics: serde_json::json!({
                    "reflection": fired,
                    "max_momentum": max_momentum,
                }),
            },
            fired,
        )
    }

    fn run_decay(&self, case: &DynamicsEvalCase) -> (DynamicsCaseResult, DecayStats) {
        let mut failures = Vec::new();
        let now = eval_now();
        let now_dt = Datetime::from(now);
        let mut stats = DecayStats::default();
        let mut weights: Vec<(f64, bool)> = Vec::new();
        for memory in &case.memories {
            let tier = MemoryTier::parse(&memory.tier);
            let anchor = now - Duration::days(memory.age_days.max(0));
            let anchor_text = anchor.to_rfc3339();
            let dynamics = MemoryDynamics {
                relevance_weight: 1.0,
                decay_rate: default_decay_rate(tier),
                access_count: memory.access_count,
                last_accessed_at: anchor_text.clone(),
                pinned: memory.pinned,
                structural_state: memory.structural.clone(),
                ..Default::default()
            };
            let effective = effective_weight(&dynamics, tier, &anchor_text, now);
            let sweep_node = SweepNode {
                tier,
                pinned: memory.pinned,
                status: "current",
                relevance_weight: 1.0,
                decay_rate: default_decay_rate(tier),
                access_count: memory.access_count,
                last_accessed_at: Some(Datetime::from(anchor)),
                last_decay_at: None,
                created_at: Some(Datetime::from(anchor)),
                structural_state: &memory.structural,
            };
            let step = sweep_step(&sweep_node, now_dt, &self.settings.decay);
            let is_important = memory.pinned || tier == MemoryTier::Slow;
            weights.push((effective, is_important));
            if is_important {
                stats.important += 1;
                if step.stale || effective < self.settings.decay.tier_floor.slow {
                    stats.amnesia += 1;
                    failures.push(format!("{} suffered amnesia", memory.id));
                }
            }
            if tier == MemoryTier::Medium && !memory.pinned {
                stats.medium_checked += 1;
                if step.stale && !memory.expected_stale {
                    stats.medium_unexpected += 1;
                    failures.push(format!("{} medium went stale unexpectedly", memory.id));
                }
                if memory.expected_stale && !step.stale {
                    failures.push(format!("{} was expected to go stale", memory.id));
                }
            }
            if memory.pinned && (effective - 1.0).abs() > 1e-12 {
                failures.push(format!("{} pinned but weight {effective}", memory.id));
            }
            if tier == MemoryTier::Slow && step.stale {
                failures.push(format!("{} slow but stale", memory.id));
            }
        }
        // Regret guard: an important memory must not fall below the 0.5
        // materialized-weight line. This is a structural guard (the slow
        // floor is 0.60), not a substitute for the retrieval-regret measure
        // owned by T5.2; it catches a broken floor/pin path.
        for (weight, important_flag) in &weights {
            if *important_flag {
                stats.regret_pairs += 1;
                if *weight < 0.5 {
                    stats.regret_inversions += 1;
                }
            }
        }
        let ok = failures.is_empty();
        (
            DynamicsCaseResult {
                id: case.id.clone(),
                kind: case.kind.clone(),
                ok,
                failures,
                metrics: serde_json::json!({
                    "important": stats.important,
                    "amnesia": stats.amnesia,
                    "medium_checked": stats.medium_checked,
                    "medium_unexpected": stats.medium_unexpected,
                    "regret_inversions": stats.regret_inversions,
                    "regret_pairs": stats.regret_pairs,
                }),
            },
            stats,
        )
    }

    fn run_synapse(&self, case: &DynamicsEvalCase) -> (DynamicsCaseResult, serde_json::Value) {
        let mut failures = Vec::new();
        let mut warm: f64 = 0.0;
        let mut cold: f64 = 0.0;
        let mut boost: f64 = 0.0;
        let mut active = HashMap::new();
        active.insert("memory:eval_b".to_string(), 1.0);
        for (index, edge) in case.edges.iter().enumerate() {
            let decayed =
                decayed_weight(edge.weight, edge.glial, edge.days, &self.settings.synapse);
            if edge.glial >= 0.5 {
                warm = warm.max(decayed);
            } else {
                cold = cold.max(decayed);
            }
            let spreading = SpreadingEdge {
                id: format!("co_activated:eval_{index}"),
                kind: "co_activated",
                from: "memory:eval_a".to_string(),
                to: "memory:eval_b".to_string(),
                synaptic_weight: decayed,
                glial_trace: edge.glial,
            };
            boost = boost.max(synaptic_boost("memory:eval_a", &active, &[spreading]));
        }
        if !case.edges.is_empty() && warm <= cold {
            failures.push(format!(
                "glial immunity failed: warm {warm:.4} <= cold {cold:.4}"
            ));
        }
        if boost <= 0.0 {
            failures.push("spreading produced no boost".to_string());
        }
        // Distinct-session LTP must beat the same-session boost.
        let now = eval_now();
        let seeded = SynapseState {
            last_session_key: Some("s1".to_string()),
            ..Default::default()
        };
        let same = coactivated(&seeded, Some("s1"), now);
        let distinct = coactivated(&seeded, Some("s2"), now);
        let same_trace = trace_of(&same);
        let distinct_trace = trace_of(&distinct);
        if distinct_trace <= same_trace {
            failures.push(format!(
                "distinct-session LTP failed: {distinct_trace:.4} <= {same_trace:.4}"
            ));
        }
        let ok = failures.is_empty();
        (
            DynamicsCaseResult {
                id: case.id.clone(),
                kind: case.kind.clone(),
                ok,
                failures,
                metrics: serde_json::json!({
                    "warm": warm,
                    "cold": cold,
                    "boost": boost,
                    "same_trace": same_trace,
                    "distinct_trace": distinct_trace,
                }),
            },
            serde_json::json!({ "warm": warm, "cold": cold, "boost": boost }),
        )
    }

    fn run_top_down(&self, case: &DynamicsEvalCase) -> (DynamicsCaseResult, serde_json::Value) {
        let mut failures = Vec::new();
        let anchors = if case.structural_broken {
            vec![("file:eval".to_string(), "changed".to_string())]
        } else {
            Vec::new()
        };
        let invariant = InvariantView {
            id: "invariant:eval".to_string(),
            scope: "team".to_string(),
            embedding: Some(case.invariant.iter().map(|value| *value as f32).collect()),
            anchors,
        };
        let event: Vec<f32> = case.event.iter().map(|value| *value as f32).collect();
        let touched = if case.structural_broken {
            vec![TouchedAnchor {
                id: "file:eval".to_string(),
                structural_state: "changed".to_string(),
            }]
        } else {
            Vec::new()
        };
        let conflict = conflict_score(Some(&event), "team", &[invariant], &touched, 8);
        if conflict.conflict_score < case.min_conflict {
            failures.push(format!(
                "conflict {:.4} below the {:.4} gate",
                conflict.conflict_score, case.min_conflict
            ));
        }
        let ok = failures.is_empty();
        (
            DynamicsCaseResult {
                id: case.id.clone(),
                kind: case.kind.clone(),
                ok,
                failures,
                metrics: serde_json::json!({
                    "conflict": conflict.conflict_score,
                    "invariant_id": conflict.invariant_id,
                }),
            },
            serde_json::json!({ "conflict": conflict.conflict_score }),
        )
    }

    fn run_promotion(&self, case: &DynamicsEvalCase) -> (DynamicsCaseResult, PromotionStats) {
        let mut failures = Vec::new();
        let mut stats = PromotionStats::default();
        for candidate in &case.candidates {
            let input = InvarInput {
                distinct_sessions: candidate.sessions,
                distinct_anchors: candidate.anchors,
                access_count: candidate.access_count,
                glial_trace_mean: candidate.glial,
                residual_surprise: candidate.residual_surprise,
                confidence: candidate.confidence,
                pinned: candidate.pinned,
            };
            let decision = promotion_decision(
                MemoryTier::parse(&candidate.tier),
                &candidate.status,
                &candidate.kind,
                &input,
                &self.settings.promotion_criteria,
            );
            let score = invar_score(&input);
            stats.checks += 1;
            if decision.promote == candidate.expected {
                stats.matched += 1;
            } else {
                failures.push(format!(
                    "{}: expected promote={}, got {} (score {score:.4})",
                    candidate.id, candidate.expected, decision.promote
                ));
            }
            if decision.promote {
                stats.promoted += 1;
            }
        }
        let ok = failures.is_empty();
        (
            DynamicsCaseResult {
                id: case.id.clone(),
                kind: case.kind.clone(),
                ok,
                failures,
                metrics: serde_json::json!({
                    "checked": stats.checks,
                    "matched": stats.matched,
                    "promoted": stats.promoted,
                }),
            },
            stats,
        )
    }

    fn run_budget(&self, case: &DynamicsEvalCase) -> (DynamicsCaseResult, f64) {
        let mut failures = Vec::new();
        let count = case.count.max(1);
        let repeat = case.content_repeat.max(1);
        let memories: Vec<Memory> = (0..count)
            .map(|index| Memory {
                id: format!("memory:eval_budget_{index}"),
                title: format!("budget memory {index}"),
                content: "x".repeat(repeat),
                kind: "fact".to_string(),
                ..Default::default()
            })
            .collect();
        let full: usize = memories.iter().map(estimate_memory_tokens).sum();
        let budgeted = apply_memory_budget(memories, case.budget.max(1));
        let savings = if full == 0 {
            0.0
        } else {
            1.0 - budgeted.tokens as f64 / full as f64
        };
        if savings < 0.15 {
            failures.push(format!("token savings {savings:.3} < 0.15"));
        }
        if !budgeted.truncated {
            failures.push("budget did not truncate".to_string());
        }
        let ok = failures.is_empty();
        (
            DynamicsCaseResult {
                id: case.id.clone(),
                kind: case.kind.clone(),
                ok,
                failures,
                metrics: serde_json::json!({
                    "full_tokens": full,
                    "budgeted_tokens": budgeted.tokens,
                    "savings": savings,
                }),
            },
            savings,
        )
    }
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

fn mean_pairwise_cos(slots: &[Vec<f32>]) -> f64 {
    let mut sum = 0.0;
    let mut count = 0usize;
    for left in 0..slots.len() {
        for right in (left + 1)..slots.len() {
            let (a, b) = (&slots[left], &slots[right]);
            if a.len() != b.len() || a.is_empty() {
                continue;
            }
            let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
            let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
            let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
            if norm_a > 0.0 && norm_b > 0.0 {
                sum += (dot / (norm_a * norm_b)).abs() as f64;
                count += 1;
            }
        }
    }
    if count == 0 {
        0.0
    } else {
        sum / count as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dataset_parses_the_shipped_yaml() {
        let dataset = load_dataset("../../evaluations/memory/dynamics.yaml").expect("dataset");
        assert!(dataset.cases.len() >= 9, "expected the full case map");
        for kind in [
            "multi_topic",
            "burst",
            "decay",
            "synapse",
            "top_down",
            "promotion",
            "budget",
        ] {
            assert!(
                dataset.cases.iter().any(|case| case.kind == kind),
                "missing {kind} case"
            );
        }
    }

    #[test]
    fn runner_passes_the_shipped_dataset() {
        let dataset = load_dataset("../../evaluations/memory/dynamics.yaml").expect("dataset");
        let report = DynamicsEvalRunner::default().run(&dataset);
        assert_eq!(report.aggregate.failed, 0, "{:?}", report.cases);
        assert_eq!(report.aggregate.multi_topic_cases, 1);
        assert_eq!(report.aggregate.decay_cases, 1);
        assert_eq!(report.aggregate.burst_cases, 2);
        assert_eq!(report.aggregate.synapse_cases, 1);
        assert_eq!(report.aggregate.top_down_cases, 2);
        assert_eq!(report.aggregate.promotion_cases, 1);
        assert_eq!(report.aggregate.budget_cases, 1);
        assert_eq!(report.aggregate.amnesia, 0);
        assert_eq!(report.aggregate.medium_unexpected, 0);
        assert_eq!(report.aggregate.regret_inversions, 0);
        assert!(report.aggregate.token_savings >= 0.15);
        assert!(report.aggregate.non_collapse_max_cos < 0.5);
        assert!(report.aggregate.reflection_gate);
        assert_eq!(report.aggregate.reflection_cases, 1);
        assert_eq!(report.aggregate.promotion_checks, 12);
        assert_eq!(report.aggregate.promotion_failures, 0);
        assert_eq!(report.aggregate.promoted, 3);
        assert!(report.gates_ok(), "{:?}", report.gate_failures());
    }

    #[test]
    fn the_report_is_deterministic() {
        let dataset = load_dataset("../../evaluations/memory/dynamics.yaml").expect("dataset");
        let runner = DynamicsEvalRunner::default();
        let first = serde_json::to_string(&runner.run(&dataset)).expect("first");
        let second = serde_json::to_string(&runner.run(&dataset)).expect("second");
        assert_eq!(first, second);
    }

    #[test]
    fn the_gate_rejects_an_unmet_budget() {
        // Two short items under a large budget: no truncation, no savings.
        let case = DynamicsEvalCase {
            id: "bad_budget".to_string(),
            kind: "budget".to_string(),
            budget: 10_000,
            count: 2,
            content_repeat: 8,
            ..base_case()
        };
        let report = DynamicsEvalRunner::default().run(&DynamicsEvalDataset {
            version: "1".to_string(),
            cases: vec![case],
        });
        assert_eq!(report.aggregate.failed, 1);
        assert!(!report.gates_ok());
        assert!(report
            .gate_failures()
            .iter()
            .any(|failure| failure.contains("case(s) failed")));
    }

    #[test]
    fn an_unknown_case_kind_fails_loudly() {
        let case = DynamicsEvalCase {
            id: "mystery".to_string(),
            kind: "mystery".to_string(),
            ..base_case()
        };
        let report = DynamicsEvalRunner::default().run(&DynamicsEvalDataset {
            version: "1".to_string(),
            cases: vec![case],
        });
        assert_eq!(report.aggregate.failed, 1);
        assert!(report.cases[0].failures[0].contains("unknown case kind"));
    }

    fn base_case() -> DynamicsEvalCase {
        DynamicsEvalCase {
            id: String::new(),
            kind: String::new(),
            note: String::new(),
            events: default_events(),
            dim: default_dim(),
            slots: default_slots(),
            topics: Vec::new(),
            noise: default_noise(),
            gradient: Vec::new(),
            surprise: default_surprise(),
            expect_reflection: true,
            max_mean_pairwise_cos: 0.0,
            min_momentum: 0.0,
            memories: Vec::new(),
            edges: Vec::new(),
            invariant: Vec::new(),
            event: Vec::new(),
            structural_broken: false,
            min_conflict: 0.0,
            candidates: Vec::new(),
            budget: 0,
            count: 0,
            content_repeat: 0,
        }
    }
}
