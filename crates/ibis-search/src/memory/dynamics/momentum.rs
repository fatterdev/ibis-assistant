//! Directional momentum, the leaky integrator, top-down conditioning and
//! bounded propagation (WQ-9 `T2.3`).
//!
//! The module is pure and deterministic: it never touches the database and
//! never reads a clock. The ingest hook (`T2.4`) supplies the elapsed time and
//! the slow invariants; the fast-weight update (`T2.2`) consumes the momentum
//! vector produced here.
//!
//! # Spec §2.3.4
//!
//! ```text
//! ĝ_t   = normalize(g_t)                        // 0 when ||g_t|| < 1e-6
//! γ_eff = 0.75 · exp(−Δt / τ)
//! α_align = <ĝ_t, M_{t−1}>                       // ∈ [−1, 1]
//! β_mod = β0 · (1 + κ · conflict_score)          // κ = top_down.kappa
//! m_t   = clamp(γ_eff·m_{t−1} + β_mod·S_t·(1 + 0.35·max(0, α_align)), 0, 1)
//! M_t   = normalize(γ_eff·M_{t−1} + (1 − γ_eff)·ĝ_t)
//! ```
//!
//! The additive `β_mod·S_t·(1+0.35·max(0,α))` term is what makes the
//! integrator accumulate **coherent** bursts while orthogonal noise is not
//! amplified: it is deliberately not a convex combination.
//!
//! # Spec §2.3.7 (top-down)
//!
//! `conflict_score = max(S_inv, S_struct)` over the active slow invariants of
//! the same project/scope, capped to the closest
//! [`MAX_TOP_DOWN_INVARIANTS`] per event. A `personal:<owner>` invariant never
//! conditions a `team` event (and vice versa): the scope must match exactly.
//!
//! # Spec §2.3.4 (propagation)
//!
//! BFS depth [`MomentumSettings::propagation_depth`], at most
//! [`MomentumSettings::propagation_max_nodes`] nodes, same project+scope,
//! `m_neighbor = max(m_neighbor, m_t · γ_prop^d · w_edge)`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::repo::ClusterState;
use super::{MomentumSettings, TopDownSettings};

/// Weight of the alignment term in the leaky integrator (`0.35` in §2.3.4).
pub const ALIGN_BOOST: f64 = 0.35;

/// Upper bound of slow invariants considered for one event (§2.3.7).
pub const MAX_TOP_DOWN_INVARIANTS: usize = 8;

/// One active slow invariant as the pure top-down score sees it.
///
/// `embedding` is `None` when the invariant carries no embedding (it then
/// contributes no semantic conflict). `anchors` maps the invariant's
/// structural anchors to their current `structural_state`
/// (`valid|changed|deleted|unknown`); an empty map is valid.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InvariantView {
    pub id: String,
    /// `team` or `personal:<owner>` — compared exactly, never merged.
    pub scope: String,
    pub embedding: Option<Vec<f32>>,
    pub anchors: Vec<(String, String)>,
}

/// One anchor the event touches, with its current structural state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TouchedAnchor {
    pub id: String,
    pub structural_state: String,
}

impl TouchedAnchor {
    /// `true` for the states that mean "the code under the invariant moved":
    /// a changed or deleted anchor is a structural conflict (§2.3.7).
    pub fn is_broken(&self) -> bool {
        matches!(
            self.structural_state.trim().to_lowercase().as_str(),
            "changed" | "deleted"
        )
    }
}

/// Result of the top-down comparison.
#[derive(Debug, Clone, PartialEq)]
pub struct TopDownConflict {
    /// `max(S_inv, S_struct)` over the capped invariants; `0.0` when none.
    pub conflict_score: f64,
    /// The invariant that produced the score (the `params.invariant_id` the
    /// reflection task carries); `None` when no invariant matched.
    pub invariant_id: Option<String>,
    /// Best semantic conflict (`1 − cos`), `0.0` when no embedding.
    pub semantic: f64,
    /// `true` when an invariant anchor is structurally broken.
    pub structural: bool,
}

impl Default for TopDownConflict {
    fn default() -> Self {
        TopDownConflict {
            conflict_score: 0.0,
            invariant_id: None,
            semantic: 0.0,
            structural: false,
        }
    }
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Unit-length copy of `values`; `None` for an empty/zero/non-finite vector.
fn normalized(values: &[f32]) -> Option<Vec<f64>> {
    if values.is_empty() || values.iter().any(|value| !value.is_finite()) {
        return None;
    }
    let max = values
        .iter()
        .map(|value| f64::from(value.abs()))
        .fold(0.0_f64, f64::max);
    if max == 0.0 {
        return None;
    }
    let scaled: Vec<f64> = values.iter().map(|value| f64::from(*value) / max).collect();
    let norm = scaled.iter().map(|value| value * value).sum::<f64>().sqrt();
    if !norm.is_finite() || norm < super::surprise::NORM_EPSILON {
        return None;
    }
    Some(scaled.iter().map(|value| value / norm).collect())
}

fn normalized_f64(values: &[f64]) -> Option<Vec<f64>> {
    let as_f32: Vec<f32> = values
        .iter()
        .map(|value| {
            if value.is_finite() && *value >= f32::MIN as f64 && *value <= f32::MAX as f64 {
                Some(*value as f32)
            } else {
                None
            }
        })
        .collect::<Option<Vec<f32>>>()?;
    normalized(&as_f32)
}

/// `γ_eff = γ_event · exp(−Δt / τ)`, clamped to `0..=1`.
///
/// A non-finite or negative `elapsed_secs` is treated as `0` (no decay), so a
/// corrupt timestamp can never freeze or amplify the integrator.
pub fn gamma_effective(gamma_event: f64, elapsed_secs: f64, tau_secs: u64) -> f64 {
    let gamma_event = if gamma_event.is_finite() {
        gamma_event.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if tau_secs == 0 {
        return 0.0;
    }
    let elapsed = if elapsed_secs.is_finite() && elapsed_secs > 0.0 {
        elapsed_secs
    } else {
        0.0
    };
    let decay = (-elapsed / tau_secs as f64).exp();
    (gamma_event * decay).clamp(0.0, 1.0)
}

/// `β_mod = β0 · (1 + κ · conflict_score)`; both inputs are clamped.
pub fn beta_modulated(beta0: f64, kappa: f64, conflict_score: f64) -> f64 {
    let beta0 = if beta0.is_finite() {
        beta0.max(0.0)
    } else {
        0.0
    };
    let kappa = if kappa.is_finite() {
        kappa.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let conflict = if conflict_score.is_finite() {
        conflict_score.clamp(0.0, 1.0)
    } else {
        0.0
    };
    beta0 * (1.0 + kappa * conflict)
}

/// `α_align = <ĝ_t, M_{t−1}> ∈ [−1, 1]`; `0.0` when either side has no
/// direction.
pub fn alignment(gradient: &[f64], momentum: &[f64]) -> f64 {
    let Some(gradient) = normalized_f64(gradient) else {
        return 0.0;
    };
    let Some(momentum) = normalized_f64(momentum) else {
        return 0.0;
    };
    if gradient.len() != momentum.len() {
        return 0.0;
    }
    dot(&gradient, &momentum).clamp(-1.0, 1.0)
}

/// One momentum step: the persisted vector, the scalar accumulator and the
/// decision inputs the reflection queue consumes.
#[derive(Debug, Clone, PartialEq)]
pub struct MomentumOutcome {
    /// `M_t`, unit length (empty when the event has no gradient direction).
    pub momentum_vec: Vec<f32>,
    /// `m_t ∈ [0, 1]`.
    pub momentum_acc: f64,
    /// `α_align ∈ [−1, 1]`.
    pub alpha_align: f64,
    /// `γ_eff` actually applied.
    pub gamma_eff: f64,
    /// `β_mod` actually applied.
    pub beta_mod: f64,
    /// `(S ≥ θ && m ≥ momentum_threshold) || m ≥ hard_threshold || S ≥ extreme`.
    pub reflection: bool,
}

/// Applies one event to the persisted momentum state (§2.3.4).
///
/// `threshold` is the Welford gate (`θ`) the surprise fold produced for this
/// event; `conflict_score` is [`conflict_score`]'s output (`0.0` when no
/// invariant applies). `elapsed_secs` is the time since the cluster's previous
/// event (`0` for the first event after a seed).
#[allow(clippy::too_many_arguments)]
pub fn update_momentum(
    state: &mut ClusterState,
    gradient: &[f64],
    surprise: f64,
    conflict_score: f64,
    elapsed_secs: f64,
    threshold: f64,
    settings: &MomentumSettings,
    top_down: &TopDownSettings,
) -> crate::Result<MomentumOutcome> {
    if !surprise.is_finite() || !threshold.is_finite() {
        return Err(crate::SearchError::other(
            "memory dynamics: momentum needs a finite surprise and threshold",
        ));
    }
    let surprise = surprise.clamp(0.0, 1.0);
    let threshold = threshold.clamp(0.0, 1.0);

    let previous = normalized(&state.momentum_vec);
    let direction = normalized_f64(gradient);
    let alpha_align = match (&direction, &previous) {
        (Some(direction), Some(previous)) => dot(direction, previous).clamp(-1.0, 1.0),
        _ => 0.0,
    };
    let gamma_eff = gamma_effective(settings.gamma_event, elapsed_secs, settings.tau_fast_secs);
    let beta_mod = beta_modulated(settings.beta0, top_down.kappa, conflict_score);
    let alignment_boost = 1.0 + ALIGN_BOOST * alpha_align.max(0.0);
    let previous_acc = if state.momentum_acc.is_finite() {
        state.momentum_acc.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let momentum_acc =
        (gamma_eff * previous_acc + beta_mod * surprise * alignment_boost).clamp(0.0, 1.0);

    // M_t: decay the previous direction, add the fresh gradient direction.
    let next = match (&direction, &previous) {
        (Some(direction), Some(previous)) => {
            let mut next = Vec::with_capacity(direction.len());
            for (gradient, momentum) in direction.iter().zip(previous) {
                next.push(gamma_eff * momentum + (1.0 - gamma_eff) * gradient);
            }
            normalized_f64(&next)
        }
        (Some(direction), None) => Some(direction.clone()),
        (None, Some(previous)) => normalized_f64(
            &previous
                .iter()
                .map(|momentum| gamma_eff * momentum)
                .collect::<Vec<f64>>(),
        ),
        (None, None) => None,
    };
    let momentum_vec: Vec<f32> = match next {
        Some(values) => {
            let mut encoded = Vec::with_capacity(values.len());
            for value in values {
                let value = value as f32;
                if !value.is_finite() {
                    return Err(crate::SearchError::other(
                        "memory dynamics: momentum overflowed f32",
                    ));
                }
                encoded.push(value);
            }
            encoded
        }
        None => Vec::new(),
    };

    let reflection = (surprise >= threshold
        && momentum_acc >= settings.reflection_momentum_threshold)
        || momentum_acc >= settings.reflection_hard_threshold
        || surprise >= settings.reflection_extreme_threshold;

    state.momentum_vec = momentum_vec.clone();
    state.momentum_acc = momentum_acc;

    Ok(MomentumOutcome {
        momentum_vec,
        momentum_acc,
        alpha_align,
        gamma_eff,
        beta_mod,
        reflection,
    })
}

/// `conflict_score` of one event against the active slow invariants (§2.3.7).
///
/// Only invariants whose `scope` equals `event_scope` are considered. The
/// result is capped to `cap` invariants (at most [`MAX_TOP_DOWN_INVARIANTS`])
/// ordered by conflict; ties keep the lexical id order so the selected
/// invariant is deterministic.
pub fn conflict_score(
    event_embedding: Option<&[f32]>,
    event_scope: &str,
    invariants: &[InvariantView],
    touched: &[TouchedAnchor],
    cap: usize,
) -> TopDownConflict {
    let cap = cap.min(MAX_TOP_DOWN_INVARIANTS);
    if cap == 0 || invariants.is_empty() {
        return TopDownConflict::default();
    }
    let event = event_embedding.and_then(normalized);
    let broken: BTreeSet<&str> = touched
        .iter()
        .filter(|anchor| anchor.is_broken())
        .map(|anchor| anchor.id.trim())
        .collect();

    let mut scored: Vec<(f64, String, f64, bool)> = Vec::new();
    for invariant in invariants {
        if invariant.scope != event_scope {
            continue;
        }
        let semantic = match (&event, &invariant.embedding) {
            (Some(event), Some(embedding)) => normalized(embedding)
                .map(|embedding| (1.0 - dot(event, &embedding)).clamp(0.0, 1.0))
                .unwrap_or(0.0),
            _ => 0.0,
        };
        let structural = invariant
            .anchors
            .iter()
            .any(|(anchor, _)| broken.contains(anchor.trim()));
        scored.push((
            semantic.max(if structural { 1.0 } else { 0.0 }),
            invariant.id.clone(),
            semantic,
            structural,
        ));
    }
    if scored.is_empty() {
        return TopDownConflict::default();
    }
    // Highest conflict first; a structural break wins a score tie (it is the
    // actionable one), then the id keeps the order deterministic.
    scored.sort_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| right.3.cmp(&left.3))
            .then_with(|| left.1.cmp(&right.1))
    });
    scored.truncate(cap);
    let (conflict_score, invariant_id, semantic, structural) = scored.remove(0);
    if conflict_score <= 0.0 {
        return TopDownConflict::default();
    }
    TopDownConflict {
        conflict_score,
        invariant_id: Some(invariant_id),
        semantic,
        structural,
    }
}

/// One edge the propagation may traverse (`derived_from`/`co_activated`).
#[derive(Debug, Clone, PartialEq)]
pub struct PropagationEdge {
    pub from: String,
    pub to: String,
    /// Synaptic weight `w_ij`; non-finite/negative weights are skipped.
    pub weight: f64,
    /// `team` or `personal:<owner>` — the same exact-scope rule as top-down.
    pub scope: String,
}

/// Bounded BFS propagation of one event's momentum to its neighbours
/// (§2.3.4): depth `propagation_depth`, at most `propagation_max_nodes`,
/// `m_neighbor = max(m_neighbor, m_t·γ_prop^d·w_edge)`.
///
/// Returns the neighbours only (the seed keeps its own value); edges whose
/// scope differs from `event_scope` are never traversed, so a personal event
/// cannot leak momentum into the team graph.
pub fn propagate_momentum(
    seed: &str,
    seed_momentum: f64,
    event_scope: &str,
    edges: &[PropagationEdge],
    settings: &MomentumSettings,
) -> BTreeMap<String, f64> {
    let mut propagated: BTreeMap<String, f64> = BTreeMap::new();
    if settings.propagation_depth == 0
        || settings.propagation_max_nodes == 0
        || !seed_momentum.is_finite()
        || seed_momentum <= 0.0
    {
        return propagated;
    }
    let mut visited: BTreeSet<String> = BTreeSet::new();
    visited.insert(seed.to_string());
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    queue.push_back((seed.to_string(), 0));

    while let Some((node, depth)) = queue.pop_front() {
        if depth >= settings.propagation_depth {
            continue;
        }
        for edge in edges {
            if edge.from != node || edge.scope != event_scope {
                continue;
            }
            if !edge.weight.is_finite() || edge.weight <= 0.0 {
                continue;
            }
            let next_depth = depth + 1;
            let factor = settings
                .propagation_gamma
                .powi(next_depth as i32)
                .clamp(0.0, 1.0);
            let value = (seed_momentum * factor * edge.weight).clamp(0.0, 1.0);
            if value <= 0.0 {
                continue;
            }
            let entry = propagated.entry(edge.to.clone()).or_insert(0.0);
            if value > *entry {
                *entry = value;
            }
            if visited.insert(edge.to.clone()) {
                if propagated.len() >= settings.propagation_max_nodes {
                    return propagated;
                }
                queue.push_back((edge.to.clone(), next_depth));
            }
        }
    }
    propagated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::dynamics::repo::{ClusterKey, ClusterState};

    fn settings() -> (MomentumSettings, TopDownSettings) {
        let dynamics = crate::memory::dynamics::DynamicsSettings::default();
        (dynamics.momentum, dynamics.top_down)
    }

    fn state() -> ClusterState {
        let key = ClusterKey::new("ibis", "team", "memory", "memory:ibis:team:crates:decision");
        ClusterState::new(&key.record_id(), &key)
    }

    fn gradient(x: f64, y: f64) -> Vec<f64> {
        vec![x, y, 0.0]
    }

    #[test]
    fn gamma_effective_decays_with_the_gap() {
        let gamma = 0.75;
        assert!((gamma_effective(gamma, 0.0, 21_600) - gamma).abs() < 1e-12);
        let half_life = gamma_effective(gamma, 21_600.0, 21_600);
        assert!((half_life - gamma / std::f64::consts::E).abs() < 1e-12);
        assert_eq!(gamma_effective(gamma, f64::NAN, 21_600), gamma);
        assert_eq!(gamma_effective(gamma, -5.0, 21_600), gamma);
        assert_eq!(gamma_effective(gamma, 10.0, 0), 0.0);
    }

    #[test]
    fn coherent_burst_accumulates_while_noise_does_not() {
        let (momentum, top_down) = settings();
        let mut coherent = state();
        let mut noisy = state();
        for step in 0..4 {
            update_momentum(
                &mut coherent,
                &gradient(0.0, 1.0),
                0.35,
                0.0,
                0.0,
                0.55,
                &momentum,
                &top_down,
            )
            .expect("coherent event");
            // Orthogonal noise: the direction flips every event, so the
            // alignment term never reinforces the previous momentum.
            let sign = if step % 2 == 0 { 1.0 } else { -1.0 };
            update_momentum(
                &mut noisy,
                &gradient(sign, 0.0),
                0.35,
                0.0,
                0.0,
                0.55,
                &momentum,
                &top_down,
            )
            .expect("noisy event");
        }
        assert!(
            coherent.momentum_acc > 0.5,
            "coherent bursts must accumulate: {}",
            coherent.momentum_acc
        );
        assert!(
            noisy.momentum_acc < coherent.momentum_acc * 0.85,
            "orthogonal noise must not accumulate as fast: {} vs {}",
            noisy.momentum_acc,
            coherent.momentum_acc
        );
        assert!(coherent.momentum_vec.iter().all(|value| value.is_finite()));
    }

    #[test]
    fn long_gap_restarts_from_surprise_and_extreme_events_escape() {
        let (momentum, top_down) = settings();
        let mut cluster = state();
        // Warm the integrator, then wait ten τ: the accumulated momentum decays.
        for _ in 0..8 {
            update_momentum(
                &mut cluster,
                &gradient(0.0, 1.0),
                0.6,
                0.0,
                0.0,
                0.55,
                &momentum,
                &top_down,
            )
            .expect("warm");
        }
        let outcome = update_momentum(
            &mut cluster,
            &gradient(0.0, 1.0),
            0.5,
            0.0,
            10.0 * momentum.tau_fast_secs as f64,
            0.55,
            &momentum,
            &top_down,
        )
        .expect("restart");
        assert!(
            outcome.gamma_eff < 1e-4,
            "a long gap must zero the decayed history: {}",
            outcome.gamma_eff
        );
        assert!(
            outcome.momentum_acc < 0.65,
            "a moderate event after a gap must not reflect: {}",
            outcome.momentum_acc
        );
        assert!(!outcome.reflection);

        let extreme = update_momentum(
            &mut cluster,
            &gradient(0.0, 1.0),
            0.95,
            0.0,
            0.0,
            0.55,
            &momentum,
            &top_down,
        )
        .expect("extreme");
        assert!(
            extreme.reflection,
            "S ≥ 0.90 is the escape hatch even below the momentum gate"
        );
    }

    #[test]
    fn top_down_raises_beta_mod_and_the_integrator() {
        let (momentum, top_down) = settings();
        let mut calm = state();
        let mut conflicted = state();
        let calm_outcome = update_momentum(
            &mut calm,
            &gradient(0.0, 1.0),
            0.6,
            0.0,
            0.0,
            0.55,
            &momentum,
            &top_down,
        )
        .expect("calm");
        let conflicted_outcome = update_momentum(
            &mut conflicted,
            &gradient(0.0, 1.0),
            0.6,
            1.0,
            0.0,
            0.55,
            &momentum,
            &top_down,
        )
        .expect("conflict");
        assert!(
            conflicted_outcome.beta_mod > calm_outcome.beta_mod,
            "β_mod must rise with the conflict: {} vs {}",
            conflicted_outcome.beta_mod,
            calm_outcome.beta_mod
        );
        assert!(
            conflicted_outcome.momentum_acc > calm_outcome.momentum_acc,
            "the integrator must rise with β_mod: {} vs {}",
            conflicted_outcome.momentum_acc,
            calm_outcome.momentum_acc
        );
    }

    #[test]
    fn top_down_conflict_is_max_of_semantic_and_structural() {
        let event = [1.0f32, 0.0, 0.0];
        let invariants = vec![
            InvariantView {
                id: "memory:slow1".to_string(),
                scope: "team".to_string(),
                embedding: Some(vec![0.0, 1.0, 0.0]),
                anchors: vec![],
            },
            InvariantView {
                id: "memory:slow2".to_string(),
                scope: "team".to_string(),
                embedding: None,
                anchors: vec![("symbol:run".to_string(), "changed".to_string())],
            },
        ];
        let touched = vec![TouchedAnchor {
            id: "symbol:run".to_string(),
            structural_state: "changed".to_string(),
        }];
        let conflict = conflict_score(Some(&event), "team", &invariants, &touched, 8);
        assert_eq!(conflict.conflict_score, 1.0);
        assert!(conflict.structural);
        assert_eq!(conflict.invariant_id.as_deref(), Some("memory:slow2"));
        assert!(conflict.semantic <= 1.0);

        // A body-only change ("valid") is not a structural conflict.
        let touched = vec![TouchedAnchor {
            id: "symbol:run".to_string(),
            structural_state: "valid".to_string(),
        }];
        let conflict = conflict_score(Some(&event), "team", &invariants, &touched, 8);
        assert!(!conflict.structural);
        assert!((conflict.semantic - 1.0).abs() < 1e-12);
        assert_eq!(conflict.invariant_id.as_deref(), Some("memory:slow1"));
    }

    #[test]
    fn top_down_never_leaks_personal_into_team() {
        let event = [1.0f32, 0.0, 0.0];
        let invariants = vec![
            InvariantView {
                id: "memory:personal".to_string(),
                scope: "personal:alice".to_string(),
                embedding: Some(vec![0.0, 1.0, 0.0]),
                anchors: vec![("symbol:run".to_string(), "deleted".to_string())],
            },
            InvariantView {
                id: "memory:team".to_string(),
                scope: "team".to_string(),
                embedding: None,
                anchors: vec![],
            },
        ];
        let touched = vec![TouchedAnchor {
            id: "symbol:run".to_string(),
            structural_state: "deleted".to_string(),
        }];
        let conflict = conflict_score(Some(&event), "team", &invariants, &touched, 8);
        assert_eq!(
            conflict.conflict_score, 0.0,
            "a personal invariant must not condition a team event"
        );
        assert_eq!(conflict.invariant_id, None);
    }

    #[test]
    fn top_down_caps_the_candidates_deterministically() {
        let event = [1.0f32, 0.0, 0.0];
        let invariants: Vec<InvariantView> = (0..12)
            .map(|index| InvariantView {
                id: format!("memory:slow{index:02}"),
                scope: "team".to_string(),
                embedding: Some(vec![1.0, index as f32 / 100.0, 0.0]),
                anchors: vec![],
            })
            .collect();
        let conflict = conflict_score(Some(&event), "team", &invariants, &[], 8);
        assert_eq!(conflict.invariant_id.as_deref(), Some("memory:slow11"));
        // The cap only bounds the work; the best score still wins.
        assert!(conflict.conflict_score > 0.0);
        let none = conflict_score(Some(&event), "team", &invariants, &[], 0);
        assert_eq!(none, TopDownConflict::default());
    }

    #[test]
    fn propagation_is_bounded_and_scope_filtered() {
        let (momentum, _) = settings();
        let mut edges = Vec::new();
        for index in 0..30 {
            edges.push(PropagationEdge {
                from: format!("memory:{index}"),
                to: format!("memory:{}", index + 1),
                weight: 1.0,
                scope: "team".to_string(),
            });
        }
        edges.push(PropagationEdge {
            from: "memory:0".to_string(),
            to: "memory:personal".to_string(),
            weight: 1.0,
            scope: "personal:alice".to_string(),
        });
        let propagated = propagate_momentum("memory:0", 0.9, "team", &edges, &momentum);
        assert!(!propagated.contains_key("memory:personal"));
        assert!(propagated.len() <= momentum.propagation_max_nodes);
        // Depth 2: memory:1 and memory:2 only.
        assert!(propagated.contains_key("memory:1"));
        assert!(propagated.contains_key("memory:2"));
        assert!(!propagated.contains_key("memory:3"));
        assert!((propagated["memory:1"] - 0.9 * 0.5).abs() < 1e-12);
        assert!((propagated["memory:2"] - 0.9 * 0.25).abs() < 1e-12);
    }

    #[test]
    fn propagation_keeps_the_strongest_path() {
        let (momentum, _) = settings();
        let edges = vec![
            PropagationEdge {
                from: "seed".to_string(),
                to: "a".to_string(),
                weight: 0.2,
                scope: "team".to_string(),
            },
            PropagationEdge {
                from: "seed".to_string(),
                to: "b".to_string(),
                weight: 1.0,
                scope: "team".to_string(),
            },
            PropagationEdge {
                from: "b".to_string(),
                to: "a".to_string(),
                weight: 1.0,
                scope: "team".to_string(),
            },
        ];
        let propagated = propagate_momentum("seed", 0.8, "team", &edges, &momentum);
        // direct 0.8*0.5*0.2 = 0.08; via b 0.8*0.25*1 = 0.2
        assert!((propagated["a"] - 0.2).abs() < 1e-12);
    }

    #[test]
    fn degenerate_inputs_stay_finite() {
        let (momentum, top_down) = settings();
        let mut cluster = state();
        for (gradient, surprise) in [
            (vec![], 0.5),
            (vec![f64::NAN, 1.0, 0.0], 0.5),
            (vec![0.0, 0.0, 0.0], 0.5),
            (vec![1.0, 0.0, 0.0], f64::NAN),
        ] {
            let outcome = update_momentum(
                &mut cluster,
                &gradient,
                surprise,
                0.0,
                0.0,
                0.55,
                &momentum,
                &top_down,
            );
            if surprise.is_nan() {
                assert!(outcome.is_err());
            } else if let Ok(outcome) = outcome {
                assert!(outcome.momentum_acc.is_finite());
                assert!(outcome.momentum_vec.iter().all(|value| value.is_finite()));
            }
        }
        assert!(cluster.momentum_acc.is_finite());
        assert!(alignment(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-12);
        assert_eq!(alignment(&[], &[1.0]), 0.0);
    }
}
