//! Memory decay and tripartite-synapse math (WQ-9 `T3.1`).
//!
//! Pure, deterministic functions: no database, no clock. Callers pass the
//! effective `now`, so tests and the future decay sweep share the same math.
//!
//! Contract (spec §2.3.5):
//! - only `memory`/`reasoning` decay; the AST and structural edges never do;
//! - `t_anchor = max(last_accessed_at, last_decay_at, created_at)` (T3.5: the
//!   most recent stamp; an older access stamp must not re-apply a weight the
//!   sweep already materialized);
//! - `λ_eff = decay_rate / (1 + 0.15·ln(1 + access_count))`;
//! - `effective = clamp(relevance · exp(-λ_eff·age_days) · structural, floor, 1)`;
//! - `pinned` is always `1.0`;
//! - tier floors: fast `0.05`, medium `0.20`, slow `0.60`.
//!
//! Synapse plasticity lives in [`super::synapse`]: edge weights decay with
//! `λ_edge = 0.02·(1 − 0.85·a)`, and a co-activation raises the glial trace by
//! `0.25` on a new session / `0.05` on the same or a missing session.

use chrono::{DateTime, Utc};
use ibis_db::tables::MemoryTier;
use ibis_db::value::Datetime;

use super::DecaySettings;
use crate::memory::MemoryDynamics;

/// Tier floors from spec §2.3.5.
pub const TIER_FLOOR_FAST: f64 = 0.05;
pub const TIER_FLOOR_MEDIUM: f64 = 0.20;
pub const TIER_FLOOR_SLOW: f64 = 0.60;

/// `structural_state` multipliers (spec §2.3.5).
pub const STRUCTURAL_VALID: f64 = 1.0;
pub const STRUCTURAL_CHANGED: f64 = 0.25;
pub const STRUCTURAL_DELETED: f64 = 0.0;
pub const STRUCTURAL_UNKNOWN: f64 = 0.75;

/// The floor for a memory tier. Unknown tier strings already parse to
/// `medium` via [`MemoryTier::parse`].
pub fn tier_floor(tier: MemoryTier) -> f64 {
    match tier {
        MemoryTier::Fast => TIER_FLOOR_FAST,
        MemoryTier::Medium => TIER_FLOOR_MEDIUM,
        MemoryTier::Slow => TIER_FLOOR_SLOW,
    }
}

/// Multiplier for `structural_state`.
///
/// An absent/empty state is treated as `valid`: legacy rows have not been
/// checked yet, and mass-penalizing them before T3.4 would be amnesia by
/// default. Explicit `unknown` gets the spec's `0.75`; unrecognized values
/// are treated as `unknown` (fail conservative but not destructive).
pub fn structural_multiplier(state: &str) -> f64 {
    match state.trim().to_ascii_lowercase().as_str() {
        "" | "valid" => STRUCTURAL_VALID,
        "changed" => STRUCTURAL_CHANGED,
        "deleted" => STRUCTURAL_DELETED,
        "unknown" => STRUCTURAL_UNKNOWN,
        _ => STRUCTURAL_UNKNOWN,
    }
}

/// Effective ranking weight of one memory at `now`.
///
/// `created_at` is the memory's row timestamp; `dynamics` carries the optional
/// access/decay anchors and the pinned/structural state. A missing or
/// unparsable timestamp means age `0` (no decay), never an accidental
/// deletion of the row from the ranking.
pub fn effective_weight(
    dynamics: &MemoryDynamics,
    tier: MemoryTier,
    created_at: &str,
    now: DateTime<Utc>,
) -> f64 {
    if dynamics.pinned {
        return 1.0;
    }

    // T3.5: the most recent stamp wins. Once the sweep materializes a weight
    // and moves `last_decay_at` forward, an older access stamp must not
    // re-apply the decay that was already materialized.
    let anchor = [
        parse_rfc3339(&dynamics.last_accessed_at),
        parse_rfc3339(&dynamics.last_decay_at),
        parse_rfc3339(created_at),
    ]
    .into_iter()
    .flatten()
    .max();
    let age_days = anchor
        .map(|at| now.signed_duration_since(at).num_seconds().max(0) as f64 / 86_400.0)
        .unwrap_or(0.0);

    let access_count = dynamics.access_count.max(0) as f64;
    let access_boost = 1.0 + 0.15 * (1.0 + access_count).ln();
    let decay_rate = if dynamics.decay_rate.is_finite() {
        dynamics.decay_rate.max(0.0)
    } else {
        0.0
    };
    let lambda = decay_rate / access_boost;
    let recency = (-lambda * age_days).exp();

    let relevance = if dynamics.relevance_weight.is_finite() {
        dynamics.relevance_weight.max(0.0)
    } else {
        1.0
    };
    let structural = structural_multiplier(&dynamics.structural_state);

    (relevance * recency * structural).clamp(tier_floor(tier), 1.0)
}

/// Convenience for retrieval: a memory whose query did not project the
/// dynamics block is treated as weight `1.0` (no decay), never as an
/// accidental floor. T3.2 applies this when the retrieval subsystem is
/// enforced.
pub fn effective_weight_for_memory(memory: &crate::memory::Memory, now: DateTime<Utc>) -> f64 {
    let Some(dynamics) = memory.dynamics.as_ref() else {
        return 1.0;
    };
    effective_weight(
        dynamics,
        MemoryTier::parse(&memory.memory_tier),
        &memory.created_at,
        now,
    )
}

fn parse_rfc3339(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

// ---------------------------------------------------------------------------
// T3.5 — incremental daily sweep
// ---------------------------------------------------------------------------

/// The decay anchor of §2.3.5: the **most recent** of last access, last sweep
/// and creation. `last_decay_at` wins once a sweep has materialized the weight;
/// an older `last_accessed_at` would otherwise double-apply the decay.
pub fn decay_anchor(
    last_accessed_at: Option<Datetime>,
    last_decay_at: Option<Datetime>,
    created_at: Option<Datetime>,
) -> Option<Datetime> {
    [last_accessed_at, last_decay_at, created_at]
        .into_iter()
        .flatten()
        .max()
}

/// Age in days, clamped to `>= 0`: a future or corrupt anchor means "no age"
/// (the node must never be amplified by a bad clock).
pub fn age_days(now: Datetime, anchor: Option<Datetime>) -> f64 {
    let Some(anchor) = anchor else {
        return 0.0;
    };
    let elapsed = now.into_inner().signed_duration_since(anchor.into_inner());
    let days = elapsed.num_milliseconds() as f64 / 1_000.0 / 86_400.0;
    if days.is_finite() && days > 0.0 {
        days
    } else {
        0.0
    }
}

/// `1 + access_boost·ln(1 + access_count)`; `access_count < 0` and a
/// non-finite/negative boost degrade to `1.0` (no boost, never a division by
/// zero or a NaN).
pub fn access_boost(access_count: i64, boost: f64) -> f64 {
    let count = access_count.max(0) as f64;
    let boost = if boost.is_finite() && boost > 0.0 {
        boost
    } else {
        0.0
    };
    1.0 + boost * (1.0 + count).ln()
}

fn finite_unit(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn finite_non_negative(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value >= 0.0 {
        value
    } else {
        fallback.max(0.0)
    }
}

/// `valid 1.0 | changed 0.25 | deleted 0.0 | unknown 0.75`, from the resolved
/// settings. An empty state (legacy row) is `valid`; an unrecognised string is
/// treated as `unknown` (conservative, not full weight).
pub fn structural_factor(state: &str, settings: &DecaySettings) -> f64 {
    match state.trim().to_lowercase().as_str() {
        "" | "valid" => 1.0,
        "changed" => finite_unit(settings.structural_changed_factor),
        "deleted" => finite_unit(settings.structural_deleted_factor),
        _ => finite_unit(settings.structural_unknown_factor),
    }
}

/// Per-tier floor from the resolved `memory.dynamics.decay.tier_floor` block.
pub fn tier_floor_with_settings(tier: MemoryTier, settings: &DecaySettings) -> f64 {
    let floor = match tier {
        MemoryTier::Fast => settings.tier_floor.fast,
        MemoryTier::Medium => settings.tier_floor.medium,
        MemoryTier::Slow => settings.tier_floor.slow,
    };
    if floor.is_finite() {
        floor.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Everything the daily `decay_sweep` needs from one `memory`/`reasoning` row.
///
/// The sweep is **incremental**: it decays the already-materialized
/// `relevance_weight` by the time elapsed since the most recent stamp and then
/// moves `last_decay_at` forward, so running it twice in one day is a no-op
/// (age ≈ 0). The structural factor is applied only to decide `stale`; it is
/// **not** folded into `relevance_weight`, because that would compound the
/// penalty on every sweep.
#[derive(Debug, Clone, PartialEq)]
pub struct SweepNode<'a> {
    pub tier: MemoryTier,
    pub pinned: bool,
    pub status: &'a str,
    pub relevance_weight: f64,
    pub decay_rate: f64,
    pub access_count: i64,
    pub last_accessed_at: Option<Datetime>,
    pub last_decay_at: Option<Datetime>,
    pub created_at: Option<Datetime>,
    pub structural_state: &'a str,
}

/// One sweep decision for a node.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SweepStep {
    /// Materialized weight to persist in `relevance_weight` (`[floor, 1.0]`).
    pub weight: f64,
    /// `true` when the effective (structural-adjusted) weight fell below the
    /// tier floor and the node is `current`, unpinned and not `slow`.
    pub stale: bool,
    /// `false` when the node is not `current` (nothing is written).
    pub applies: bool,
}

/// The incremental decay step of one node (`T3.5`).
///
/// Pinned nodes materialize `1.0`; `slow` nodes never go stale (floor 0.60);
/// `fast`/`medium` nodes go stale when their structural-adjusted weight falls
/// **strictly below** the floor. A non-`current` row is left untouched.
pub fn sweep_step(node: &SweepNode<'_>, now: Datetime, settings: &DecaySettings) -> SweepStep {
    let status = node.status.trim().to_lowercase();
    if !status.is_empty() && status != "current" {
        return SweepStep {
            weight: node.relevance_weight,
            stale: false,
            applies: false,
        };
    }

    let floor = tier_floor_with_settings(node.tier, settings);
    if node.pinned {
        return SweepStep {
            weight: 1.0,
            stale: false,
            applies: true,
        };
    }

    let anchor = decay_anchor(node.last_accessed_at, node.last_decay_at, node.created_at);
    let age = age_days(now, anchor);
    let rate = finite_non_negative(node.decay_rate, settings.default_rate);
    let boost = access_boost(node.access_count, settings.access_boost);
    let lambda = rate / boost;
    let recency = (-lambda * age).exp();
    let base = finite_non_negative(node.relevance_weight, 1.0).min(1.0);
    let raw = base * recency;
    let weight = if raw.is_finite() {
        raw.clamp(floor, 1.0)
    } else {
        floor
    };
    let structural = structural_factor(node.structural_state, settings);
    let effective = (raw * structural).clamp(0.0, 1.0);
    let stale = node.tier != MemoryTier::Slow && effective < floor - 1e-12;
    SweepStep {
        weight,
        stale,
        applies: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn at(days_ago: i64) -> String {
        (Utc::now() - Duration::days(days_ago)).to_rfc3339()
    }

    fn dynamics() -> MemoryDynamics {
        MemoryDynamics::default()
    }

    #[test]
    fn fresh_memory_is_one() {
        let now = Utc::now();
        let weight = effective_weight(&dynamics(), MemoryTier::Medium, &now.to_rfc3339(), now);
        assert!((weight - 1.0).abs() < 1e-9, "{weight}");
    }

    #[test]
    fn old_fast_hits_the_fast_floor() {
        let now = Utc::now();
        let weight = effective_weight(&dynamics(), MemoryTier::Fast, &at(1_000), now);
        assert!((weight - TIER_FLOOR_FAST).abs() < 1e-9, "{weight}");
    }

    #[test]
    fn old_slow_hits_the_slow_floor() {
        let now = Utc::now();
        let weight = effective_weight(&dynamics(), MemoryTier::Slow, &at(1_000), now);
        assert!((weight - TIER_FLOOR_SLOW).abs() < 1e-9, "{weight}");
    }

    #[test]
    fn changed_and_deleted_apply_structural_multipliers() {
        let now = Utc::now();
        let mut changed = dynamics();
        changed.structural_state = "changed".into();
        let weight = effective_weight(&changed, MemoryTier::Medium, &now.to_rfc3339(), now);
        assert!((weight - 0.25).abs() < 1e-9, "{weight}");

        let mut deleted = dynamics();
        deleted.structural_state = "deleted".into();
        let weight = effective_weight(&deleted, MemoryTier::Medium, &now.to_rfc3339(), now);
        assert!((weight - TIER_FLOOR_MEDIUM).abs() < 1e-9, "{weight}");
    }

    #[test]
    fn pinned_is_always_one() {
        let now = Utc::now();
        let mut pinned = dynamics();
        pinned.pinned = true;
        pinned.structural_state = "deleted".into();
        let weight = effective_weight(&pinned, MemoryTier::Fast, &at(10_000), now);
        assert!((weight - 1.0).abs() < 1e-9, "{weight}");
    }

    #[test]
    fn last_accessed_at_wins_over_created_at() {
        let now = Utc::now();
        let mut fresh = dynamics();
        fresh.last_accessed_at = now.to_rfc3339();
        let weight = effective_weight(&fresh, MemoryTier::Medium, &at(1_000), now);
        assert!((weight - 1.0).abs() < 1e-9, "{weight}");
    }

    #[test]
    fn last_decay_at_is_the_second_anchor() {
        let now = Utc::now();
        let mut fresh = dynamics();
        fresh.last_decay_at = now.to_rfc3339();
        let weight = effective_weight(&fresh, MemoryTier::Medium, &at(1_000), now);
        assert!((weight - 1.0).abs() < 1e-9, "{weight}");
    }

    #[test]
    fn access_count_slows_the_decay() {
        let now = Utc::now();
        let created = at(30);
        let cold = effective_weight(&dynamics(), MemoryTier::Medium, &created, now);
        let mut hot = dynamics();
        hot.access_count = 100;
        let warm = effective_weight(&hot, MemoryTier::Medium, &created, now);
        assert!(warm > cold, "hot={warm} cold={cold}");
    }

    #[test]
    fn unparsable_timestamps_do_not_decay() {
        let now = Utc::now();
        let weight = effective_weight(&dynamics(), MemoryTier::Fast, "not-a-date", now);
        assert!((weight - 1.0).abs() < 1e-9, "{weight}");
    }

    #[test]
    fn older_is_never_heavier() {
        let now = Utc::now();
        let young = effective_weight(&dynamics(), MemoryTier::Medium, &at(30), now);
        let old = effective_weight(&dynamics(), MemoryTier::Medium, &at(60), now);
        assert!(old <= young, "old={old} young={young}");
    }

    #[test]
    fn extreme_values_stay_finite() {
        let now = Utc::now();
        let mut extreme = dynamics();
        extreme.access_count = i64::MAX;
        extreme.relevance_weight = f64::INFINITY;
        extreme.decay_rate = f64::INFINITY;
        extreme.structural_state = "unknown".into();
        let weight = effective_weight(&extreme, MemoryTier::Medium, &at(1_000_000), now);
        assert!(weight.is_finite(), "{weight}");
        assert!((0.0..=1.0).contains(&weight), "{weight}");
    }

    #[test]
    fn missing_dynamics_projection_means_no_decay() {
        let now = Utc::now();
        let memory = crate::memory::Memory {
            memory_tier: "fast".into(),
            created_at: at(10_000),
            dynamics: None,
            ..Default::default()
        };
        let weight = effective_weight_for_memory(&memory, now);
        assert!((weight - 1.0).abs() < 1e-9, "{weight}");
    }

    #[test]
    fn relevance_is_clamped_to_one() {
        let now = Utc::now();
        let mut loud = dynamics();
        loud.relevance_weight = 5.0;
        let weight = effective_weight(&loud, MemoryTier::Medium, &now.to_rfc3339(), now);
        assert!((weight - 1.0).abs() < 1e-9, "{weight}");
    }

    fn sweep_settings() -> crate::memory::dynamics::DecaySettings {
        crate::memory::dynamics::DecaySettings {
            default_rate: 0.02,
            access_boost: 0.15,
            structural_changed_factor: 0.25,
            structural_deleted_factor: 0.0,
            structural_unknown_factor: 0.75,
            min_weight: 0.15,
            tier_floor: crate::memory::dynamics::TierFloorSettings {
                fast: 0.05,
                medium: 0.20,
                slow: 0.60,
            },
        }
    }

    fn dt(days_ago: i64) -> Datetime {
        Datetime::from(Utc::now() - Duration::days(days_ago))
    }

    fn sweep_node(tier: MemoryTier, age_days: i64) -> SweepNode<'static> {
        SweepNode {
            tier,
            pinned: false,
            status: "current",
            relevance_weight: 1.0,
            decay_rate: 0.02,
            access_count: 0,
            last_accessed_at: Some(dt(age_days)),
            last_decay_at: None,
            created_at: Some(dt(age_days)),
            structural_state: "valid",
        }
    }

    #[test]
    fn anchor_prefers_the_most_recent_stamp() {
        let access = dt(1);
        let sweep = dt(10);
        let created = dt(100);
        assert_eq!(
            decay_anchor(Some(access), Some(sweep), Some(created)),
            Some(access)
        );
        assert_eq!(
            decay_anchor(Some(dt(10)), Some(access), Some(created)),
            Some(access)
        );
        assert_eq!(decay_anchor(None, Some(sweep), Some(created)), Some(sweep));
        assert_eq!(decay_anchor(None, None, Some(created)), Some(created));
        assert_eq!(decay_anchor(None, None, None), None);
    }

    #[test]
    fn newer_sweep_stamp_wins_over_an_older_access_stamp() {
        let now = Utc::now();
        let mut fresh = dynamics();
        fresh.last_accessed_at = at(100);
        fresh.last_decay_at = now.to_rfc3339();
        let weight = effective_weight(&fresh, MemoryTier::Medium, &at(1_000), now);
        assert!((weight - 1.0).abs() < 1e-9, "{weight}");
    }

    #[test]
    fn sweep_materializes_and_is_idempotent_within_the_same_clock() {
        let settings = sweep_settings();
        let mut node = sweep_node(MemoryTier::Medium, 20);
        node.relevance_weight = 0.8;
        node.last_decay_at = Some(dt(10));
        node.created_at = Some(dt(30));
        let step = sweep_step(&node, dt(0), &settings);
        assert!(step.applies);
        assert!(!step.stale);
        assert!((step.weight - 0.8 * (-0.02 * 10.0f64).exp()).abs() < 1e-9);

        let mut second = node;
        second.relevance_weight = step.weight;
        second.last_decay_at = Some(dt(0));
        let again = sweep_step(&second, dt(0), &settings);
        assert!((again.weight - step.weight).abs() < 1e-12);
        assert!(!again.stale);
    }

    #[test]
    fn pinned_and_slow_never_go_stale() {
        let settings = sweep_settings();
        let mut pinned = sweep_node(MemoryTier::Fast, 100_000);
        pinned.pinned = true;
        let step = sweep_step(&pinned, dt(0), &settings);
        assert_eq!(step.weight, 1.0);
        assert!(!step.stale);

        let slow = sweep_node(MemoryTier::Slow, 100_000);
        let step = sweep_step(&slow, dt(0), &settings);
        assert!(!step.stale, "slow rows never go stale");
        assert!((step.weight - 0.60).abs() < 1e-9);
    }

    #[test]
    fn non_current_rows_are_not_touched() {
        let settings = sweep_settings();
        let mut node = sweep_node(MemoryTier::Medium, 100_000);
        node.status = "archived";
        let step = sweep_step(&node, dt(0), &settings);
        assert!(!step.applies);
        assert!(!step.stale);
        assert_eq!(step.weight, node.relevance_weight);
    }
}
