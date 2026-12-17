//! Retrieval-side dynamics math (WQ-9 `T3.2`).
//!
//! Pure helpers used by `memory_search` and `ask_project`:
//! - `dyn = 0.60·effective + 0.25·momentum_acc + 0.15·tier_prior`;
//! - `final = base·(0.75 + 0.25·dyn) + 0.05·pinned + 0.15·syn`;
//! - `syn = tanh(Σ w_ij·(1 + 0.5·a_ij)·act(j))` over the one-hop edges whose
//!   `out` endpoint is in the active context.
//!
//! The database read (`load_edges_for_spreading`) stays in the repository;
//! this module only does the arithmetic.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use ibis_db::tables::MemoryTier;

use crate::memory::dynamics::decay;
use crate::memory::dynamics::repo::{plain_record_id, SpreadingEdge};
use crate::memory::Memory;

/// Tier priors from spec §2.3.8.
pub const TIER_PRIOR_FAST: f64 = 0.40;
pub const TIER_PRIOR_MEDIUM: f64 = 0.70;
pub const TIER_PRIOR_SLOW: f64 = 1.00;
/// Edges below this weight are skipped by spreading (spec §2.3.6).
pub const SPREADING_MIN_WEIGHT: f64 = 0.10;
/// Spreading additive weight in the final rank.
pub const SPREADING_WEIGHT: f64 = 0.15;

/// One memory's dynamics contribution at a point in time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetrievalDynamics {
    pub effective: f64,
    pub momentum: f64,
    pub tier_prior: f64,
    pub pinned: f64,
    /// `0.60·effective + 0.25·momentum + 0.15·tier_prior`.
    pub score: f64,
}

/// Tier prior used by the `dyn` term.
pub fn tier_prior(tier: MemoryTier) -> f64 {
    match tier {
        MemoryTier::Fast => TIER_PRIOR_FAST,
        MemoryTier::Medium => TIER_PRIOR_MEDIUM,
        MemoryTier::Slow => TIER_PRIOR_SLOW,
    }
}

/// Computes the dynamics contribution for a memory. `None` when the query did
/// not project the dynamics block, so a narrow projection keeps weight `1.0`
/// and does not pretend the row decayed.
pub fn for_memory(memory: &Memory, now: DateTime<Utc>) -> Option<RetrievalDynamics> {
    let dynamics = memory.dynamics.as_ref()?;
    Some(from_parts(
        dynamics,
        MemoryTier::parse(&memory.memory_tier),
        &memory.created_at,
        now,
    ))
}

/// [`for_memory`] for callers that carry the dynamics fields directly
/// (`ask_project` channels decode a `ChunkResult`, not a full `Memory`).
pub fn from_parts(
    dynamics: &crate::memory::MemoryDynamics,
    tier: MemoryTier,
    created_at: &str,
    now: DateTime<Utc>,
) -> RetrievalDynamics {
    let effective = decay::effective_weight(dynamics, tier, created_at, now);
    let momentum = dynamics.momentum_acc.clamp(0.0, 1.0);
    let prior = tier_prior(tier);
    RetrievalDynamics {
        effective,
        momentum,
        tier_prior: prior,
        pinned: if dynamics.pinned { 1.0 } else { 0.0 },
        score: 0.60 * effective + 0.25 * momentum + 0.15 * prior,
    }
}

/// Final retrieval score for one candidate.
pub fn rank(base: f64, dynamics: &RetrievalDynamics, synaptic: f64) -> f64 {
    base * (0.75 + 0.25 * dynamics.score) + 0.05 * dynamics.pinned + SPREADING_WEIGHT * synaptic
}

/// `syn(i)` for one candidate. `active` maps plain record ids to their
/// activation (`1.0` for the top-K context; the caller may pass a normalized
/// score). Edges with `w < 0.10`, self-edges and edges whose `out` is not
/// active contribute nothing.
pub fn synaptic_boost(
    candidate: &str,
    active: &HashMap<String, f64>,
    edges: &[SpreadingEdge],
) -> f64 {
    let candidate = plain_record_id(candidate);
    let mut sum = 0.0;
    for edge in edges {
        if edge.from != candidate || edge.to == candidate {
            continue;
        }
        if edge.synaptic_weight < SPREADING_MIN_WEIGHT {
            continue;
        }
        let Some(activation) = active.get(&edge.to) else {
            continue;
        };
        if !activation.is_finite() || *activation <= 0.0 {
            continue;
        }
        let glial = if edge.glial_trace.is_finite() {
            edge.glial_trace.clamp(0.0, 1.0)
        } else {
            0.0
        };
        sum += edge.synaptic_weight * (1.0 + 0.5 * glial) * activation;
    }
    sum.tanh()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryDynamics;

    fn memory(dynamics: Option<MemoryDynamics>) -> Memory {
        Memory {
            memory_tier: "medium".into(),
            created_at: Utc::now().to_rfc3339(),
            dynamics,
            ..Default::default()
        }
    }

    #[test]
    fn tier_priors_match_the_spec() {
        assert_eq!(tier_prior(MemoryTier::Fast), 0.40);
        assert_eq!(tier_prior(MemoryTier::Medium), 0.70);
        assert_eq!(tier_prior(MemoryTier::Slow), 1.00);
    }

    #[test]
    fn missing_dynamics_has_no_contribution() {
        assert!(for_memory(&memory(None), Utc::now()).is_none());
    }

    #[test]
    fn fresh_medium_dynamics_score() {
        let dynamics = MemoryDynamics::default();
        let value = for_memory(&memory(Some(dynamics)), Utc::now()).expect("dynamics");
        assert!((value.effective - 1.0).abs() < 1e-9);
        assert!((value.score - (0.60 + 0.15 * 0.70)).abs() < 1e-9);
    }

    #[test]
    fn rank_uses_the_dyn_multiplier_and_pinned_bonus() {
        let dynamics = RetrievalDynamics {
            effective: 1.0,
            momentum: 0.0,
            tier_prior: 0.70,
            pinned: 1.0,
            score: 0.705,
        };
        let final_score = rank(0.5, &dynamics, 0.0);
        assert!((final_score - (0.5 * (0.75 + 0.25 * 0.705) + 0.05)).abs() < 1e-9);
    }

    #[test]
    fn spreading_sums_only_active_one_hop_edges() {
        let edges = vec![
            SpreadingEdge {
                id: "co_activated:a".into(),
                kind: "co_activated",
                from: "memory:a".into(),
                to: "memory:b".into(),
                synaptic_weight: 1.0,
                glial_trace: 0.5,
            },
            SpreadingEdge {
                id: "co_activated:c".into(),
                kind: "co_activated",
                from: "memory:a".into(),
                to: "memory:c".into(),
                synaptic_weight: 0.05,
                glial_trace: 1.0,
            },
        ];
        let active = HashMap::from([("memory:b".to_string(), 1.0), ("memory:c".to_string(), 1.0)]);
        let boost = synaptic_boost("memory:a", &active, &edges);
        assert!((boost - 1.25f64.tanh()).abs() < 1e-9, "{boost}");
        assert_eq!(synaptic_boost("memory:b", &active, &edges), 0.0);
    }

    #[test]
    fn spreading_ignores_inactive_and_non_finite_activation() {
        let edges = vec![SpreadingEdge {
            id: "co_activated:a".into(),
            kind: "co_activated",
            from: "memory:a".into(),
            to: "memory:b".into(),
            synaptic_weight: 1.0,
            glial_trace: 0.0,
        }];
        assert_eq!(synaptic_boost("memory:a", &HashMap::new(), &edges), 0.0);
        let active = HashMap::from([("memory:b".to_string(), f64::NAN)]);
        assert_eq!(synaptic_boost("memory:a", &active, &edges), 0.0);
    }
}
