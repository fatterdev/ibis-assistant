//! Memory dynamics: feature flag, resolved settings and the shadow gate
//! (WQ-9 `T0.2`).
//!
//! The raw `memory.dynamics` block lives in
//! [`ibis_core::config::MemoryDynamicsConfig`]; this module resolves it once
//! per boot/service rebuild with [`DynamicsSettings::from_config`]. Every
//! numeric value is clamped to a sane range and every clamp (or unknown
//! `mode`) logs a `tracing::warn!`; resolution **never** fails the boot,
//! mirroring [`crate::agentic::AgenticSettings`].
//!
//! The master flag defaults to `false`. [`DynamicsGate`] is the single
//! decision point for the later task waves:
//!
//! - `enabled=false` (or `mode=off`) → [`DynamicsDecision::Disabled`], every
//!   method is a no-op;
//! - `mode=shadow` → [`DynamicsDecision::Shadow`], signals may be computed
//!   and logged via [`log_shadow`] (target `dynamics_shadow`) but ranking and
//!   the database are untouched;
//! - `mode=enforce` → [`DynamicsDecision::Apply`], the subsystem may write.
//!
//! Per-subsystem switches (`ingest`, `retrieval`, `promotion`, `decay_sweep`)
//! gate the individual rollout stages; the master flag alone changes nothing.

use ibis_core::config::MemoryDynamicsConfig;
use ibis_db::tables::MemoryClusterRow;

/// SurrealQL fragment mirroring [`decay::decay_anchor`]: the age in days from
/// the most recent of `last_decay_at`/`last_accessed_at`/`created_at`, clamped
/// to zero (clock skew must never raise a weight). `fallback` is used when no
/// stamp exists (`0` for materialization, `NONE` for projections).
pub fn decay_age_days_sql(fallback: &str) -> String {
    format!(
        "IF last_decay_at != NONE \
           AND (last_accessed_at = NONE OR last_decay_at > last_accessed_at) \
           AND (created_at = NONE OR last_decay_at > created_at) \
         THEN math::max([0.0, duration::days(time::now() - last_decay_at)]) \
         ELSE (IF last_accessed_at != NONE \
             AND (created_at = NONE OR last_accessed_at > created_at) \
         THEN math::max([0.0, duration::days(time::now() - last_accessed_at)]) \
         ELSE (IF created_at != NONE \
         THEN math::max([0.0, duration::days(time::now() - created_at)]) \
         ELSE {fallback} END) END) END"
    )
}

pub mod access;
pub mod decay;
pub mod ingest;
pub mod momentum;
pub mod promotion;
pub mod repo;
pub mod retrieval;
pub mod surprise;
pub mod sweep;
pub mod synapse;
pub mod tier;

pub use access::{AccessAndSynapseBuffer, SharedAccessBuffer};
pub use decay::{
    access_boost, age_days, decay_anchor, effective_weight, structural_factor,
    structural_multiplier, sweep_step, tier_floor, tier_floor_with_settings, SweepNode, SweepStep,
};
pub use promotion::{PromotionReport, DEFAULT_PROMOTION_BATCH};
pub use sweep::{SweepReport, DEFAULT_SWEEP_BATCH};
pub use tier::{
    default_decay_rate, default_pinned, default_tier, default_tier_for, invar_score,
    promotion_decision, InvarInput, PromotionDecision, PromotionGate, PROMOTION_KINDS,
};

/// Tracing target of the shadow decision log (one debug line per event when
/// `mode=shadow`; never on the enforce/off paths).
pub const DYNAMICS_SHADOW_TARGET: &str = "dynamics_shadow";

/// Encodes `K` unit slots of `dim` values into the flat `K × dim` array stored
/// in `memory_cluster.slots` (WQ-9 §2.2.4: SurrealDB 4.0 does not guarantee
/// `array<array<f16>>`, so the row stores one flat array).
///
/// `dim` is the boot's effective embedding dimension, never the 768 constant.
/// Every slot must be exactly `dim` long: vectors are never truncated or padded
/// silently (same rule as [`ibis_db::value::Embedding::validate_dimension`]).
pub fn encode_slots(slots: &[Vec<f32>], dim: usize) -> crate::Result<Vec<f32>> {
    if dim == 0 {
        return Err(crate::SearchError::other(
            "memory cluster slots: dimension must be greater than zero",
        ));
    }
    let mut flat = Vec::with_capacity(slots.len().saturating_mul(dim));
    for (index, slot) in slots.iter().enumerate() {
        if slot.len() != dim {
            return Err(crate::SearchError::other(format!(
                "memory cluster slot {index} has {} values, expected {dim}",
                slot.len()
            )));
        }
        flat.extend_from_slice(slot);
    }
    Ok(flat)
}

/// Splits a flat `K × dim` array into `K` slots of `dim` values.
///
/// An empty array is a valid empty cluster state (no slot allocated yet); a
/// length that is not a multiple of `dim` is a decode error, never a guess.
pub fn decode_slots(flat: &[f32], dim: usize) -> crate::Result<Vec<Vec<f32>>> {
    if dim == 0 {
        return Err(crate::SearchError::other(
            "memory cluster slots: dimension must be greater than zero",
        ));
    }
    if flat.is_empty() {
        return Ok(Vec::new());
    }
    if !flat.len().is_multiple_of(dim) {
        return Err(crate::SearchError::other(format!(
            "memory cluster slots: {} values are not a multiple of dimension {dim}",
            flat.len()
        )));
    }
    Ok(flat.chunks_exact(dim).map(<[f32]>::to_vec).collect())
}

/// Decodes the slot state of one `memory_cluster` row; an absent `slots` field
/// (new cluster) decodes to an empty state.
pub fn decode_cluster_slots(row: &MemoryClusterRow, dim: usize) -> crate::Result<Vec<Vec<f32>>> {
    match row.slots.as_ref() {
        Some(flat) => decode_slots(&flat.0, dim),
        None => Ok(Vec::new()),
    }
}

/// Dynamics rollout mode (`memory.dynamics.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DynamicsMode {
    /// Feature off: no computation, no logging.
    Off,
    /// Compute and log, never apply (default).
    #[default]
    Shadow,
    /// Apply the dynamics changes.
    Enforce,
}

impl DynamicsMode {
    /// Parses the config value (`None` = unknown/empty).
    pub fn parse(value: &str) -> Option<DynamicsMode> {
        match value.trim().to_lowercase().as_str() {
            "off" => Some(DynamicsMode::Off),
            "shadow" => Some(DynamicsMode::Shadow),
            "enforce" => Some(DynamicsMode::Enforce),
            _ => None,
        }
    }

    /// Resolves the config value; unknown/empty values log a warning and fall
    /// back to the shadow default (the safe rollout stage).
    pub fn resolve(value: &str) -> DynamicsMode {
        match DynamicsMode::parse(value) {
            Some(mode) => mode,
            None => {
                tracing::warn!(
                    "memory.dynamics.mode \"{value}\" is not off|shadow|enforce; using shadow"
                );
                DynamicsMode::Shadow
            }
        }
    }

    /// Stable lowercase name used in logs and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            DynamicsMode::Off => "off",
            DynamicsMode::Shadow => "shadow",
            DynamicsMode::Enforce => "enforce",
        }
    }
}

/// What a dynamics call site is allowed to do for the current settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicsDecision {
    /// Flag off or `mode=off`: skip computation entirely.
    Disabled,
    /// Shadow rollout: compute signals, log them, never apply.
    Shadow,
    /// Enforce: apply the changes.
    Apply,
}

/// Resolved fast-weight settings (`memory.dynamics.fast_weights`).
#[derive(Debug, Clone, PartialEq)]
pub struct FastWeightsSettings {
    pub slots: usize,
    pub tau_attn: f64,
    pub eta_slot: f64,
    pub mu_slot: f64,
    pub alloc_threshold: f64,
    pub gamma_slot: f64,
}

/// Resolved surprise settings (`memory.dynamics.surprise`).
#[derive(Debug, Clone, PartialEq)]
pub struct SurpriseSettings {
    pub semantic_weight: f64,
    pub structural_weight: f64,
    pub ticket_weight: f64,
    pub theta_min: f64,
    pub theta_max: f64,
    pub theta_k: f64,
    pub cold_start_threshold: f64,
    pub min_members_for_dynamic_threshold: usize,
}

/// Resolved momentum settings (`memory.dynamics.momentum`).
#[derive(Debug, Clone, PartialEq)]
pub struct MomentumSettings {
    pub gamma_event: f64,
    pub beta0: f64,
    pub tau_fast_secs: u64,
    pub tau_medium_secs: u64,
    pub tau_slow_secs: u64,
    pub propagation_depth: usize,
    pub propagation_max_nodes: usize,
    pub propagation_gamma: f64,
    pub reflection_momentum_threshold: f64,
    pub reflection_hard_threshold: f64,
    pub reflection_extreme_threshold: f64,
}

/// Resolved top-down settings (`memory.dynamics.top_down`).
#[derive(Debug, Clone, PartialEq)]
pub struct TopDownSettings {
    pub kappa: f64,
}

/// Resolved synapse settings (`memory.dynamics.synapse`).
#[derive(Debug, Clone, PartialEq)]
pub struct SynapseSettings {
    pub lambda_base: f64,
    pub lambda_g: f64,
    pub glial_boost_distinct_session: f64,
    pub glial_boost_same_session: f64,
    pub w_min: f64,
    pub w_max: f64,
}

/// Resolved per-tier decay floors (`memory.dynamics.decay.tier_floor`).
#[derive(Debug, Clone, PartialEq)]
pub struct TierFloorSettings {
    pub fast: f64,
    pub medium: f64,
    pub slow: f64,
}

/// Resolved decay settings (`memory.dynamics.decay`).
#[derive(Debug, Clone, PartialEq)]
pub struct DecaySettings {
    pub default_rate: f64,
    pub access_boost: f64,
    pub structural_changed_factor: f64,
    pub structural_deleted_factor: f64,
    pub structural_unknown_factor: f64,
    pub min_weight: f64,
    pub tier_floor: TierFloorSettings,
}

/// Resolved promotion criteria (`memory.dynamics.promotion`).
#[derive(Debug, Clone, PartialEq)]
pub struct PromotionSettings {
    pub min_sessions: usize,
    pub min_anchors: usize,
    pub min_access_count: usize,
    pub min_glial_trace: f64,
    pub min_confidence: f64,
    pub residual_surprise_max: f64,
    pub residual_gamma: f64,
    pub slow_pass_interval_secs: u64,
}

/// Resolved buffer settings (`memory.dynamics.buffer`).
#[derive(Debug, Clone, PartialEq)]
pub struct BufferSettings {
    pub flush_interval_secs: u64,
    pub flush_entries: usize,
}

/// Resolved access-log settings (`memory.dynamics.access_log`).
#[derive(Debug, Clone, PartialEq)]
pub struct AccessLogSettings {
    pub enabled: bool,
    pub top_hits: usize,
    pub retention_days: u32,
}

/// Resolved reflection settings (`memory.dynamics.reflection`).
#[derive(Debug, Clone, PartialEq)]
pub struct ReflectionSettings {
    pub cooldown_secs: u64,
    pub max_tasks_per_project: usize,
}

/// Resolved payload budgets (`memory.dynamics.payload_budget`).
#[derive(Debug, Clone, PartialEq)]
pub struct PayloadBudgetSettings {
    pub session_context_max_tokens: usize,
    pub memory_search_max_tokens: usize,
    pub memory_expand_max_tokens: usize,
    /// WQ-9 T4.2 residual 1: cap for the fixed session sections (working
    /// state, rules, recent failures), independent from the semantic budget.
    pub fixed_sections_max_tokens: usize,
}

/// Clamp ranges used by [`DynamicsSettings::from_config`]. Exposed so tests
/// and later task waves share one source of truth.
pub mod limits {
    pub const SLOTS: (u32, u32) = (1, 256);
    pub const TAU_ATTN: (f64, f64) = (0.01, 10.0);
    pub const UNIT: (f64, f64) = (0.0, 1.0);
    pub const THETA_K: (f64, f64) = (0.0, 10.0);
    pub const MIN_MEMBERS: (u32, u32) = (2, 1_000);
    pub const BETA0: (f64, f64) = (0.0, 10.0);
    pub const TAU_SECS: (u64, u64) = (1, 315_360_000);
    pub const PROPAGATION_DEPTH: (u32, u32) = (0, 8);
    pub const PROPAGATION_NODES: (u32, u32) = (1, 1_000);
    pub const SYNAPSE_WEIGHT: (f64, f64) = (0.0, 10.0);
    pub const MIN_SESSIONS: (u32, u32) = (1, 1_000);
    pub const MIN_ACCESS_COUNT: (u32, u32) = (0, 1_000_000);
    pub const SLOW_PASS_SECS: (u64, u64) = (60, 31_536_000);
    pub const FLUSH_INTERVAL_SECS: (u64, u64) = (1, 3_600);
    pub const FLUSH_ENTRIES: (u32, u32) = (1, 100_000);
    pub const TOP_HITS: (u32, u32) = (0, 1_000);
    pub const RETENTION_DAYS: (u32, u32) = (1, 3_650);
    pub const COOLDOWN_SECS: (u64, u64) = (0, 86_400);
    pub const MAX_TASKS: (u32, u32) = (0, 1_000);
    pub const PAYLOAD_TOKENS: (u32, u32) = (128, 1_000_000);
    /// The fixed sections are a small part of the session payload; 100k is
    /// already far above any realistic rules/failures/working-state block.
    pub const FIXED_SECTIONS_TOKENS: (u32, u32) = (128, 100_000);
}

/// Resolved `memory.dynamics` settings. Produced once per boot/service
/// rebuild; cheap to clone and shared read-only by the dynamics call sites.
#[derive(Debug, Clone, PartialEq)]
pub struct DynamicsSettings {
    pub enabled: bool,
    pub mode: DynamicsMode,
    pub ingest: bool,
    pub retrieval: bool,
    pub promotion: bool,
    pub decay_sweep: bool,
    pub fast_weights: FastWeightsSettings,
    pub surprise: SurpriseSettings,
    pub momentum: MomentumSettings,
    pub top_down: TopDownSettings,
    pub synapse: SynapseSettings,
    pub decay: DecaySettings,
    /// Invariance criteria of the `promotion` subsystem (the switch itself is
    /// [`DynamicsSettings::promotion`]).
    pub promotion_criteria: PromotionSettings,
    pub buffer: BufferSettings,
    pub access_log: AccessLogSettings,
    pub reflection: ReflectionSettings,
    pub payload_budget: PayloadBudgetSettings,
}

impl Default for DynamicsSettings {
    fn default() -> Self {
        DynamicsSettings::from_config(&MemoryDynamicsConfig::default())
    }
}

impl DynamicsSettings {
    /// Clamps + resolves the raw `memory.dynamics` block. Every clamp and
    /// every unknown `mode` logs a warning; resolution never fails.
    pub fn from_config(cfg: &MemoryDynamicsConfig) -> Self {
        let mode = DynamicsMode::resolve(&cfg.mode);

        let fast_weights = FastWeightsSettings {
            slots: clamp_u32(
                cfg.fast_weights.slots,
                limits::SLOTS.0,
                limits::SLOTS.1,
                "memory.dynamics.fast_weights.slots",
            ) as usize,
            tau_attn: clamp_f64(
                cfg.fast_weights.tau_attn,
                limits::TAU_ATTN.0,
                limits::TAU_ATTN.1,
                0.15,
                "memory.dynamics.fast_weights.tau_attn",
            ),
            eta_slot: clamp_f64(
                cfg.fast_weights.eta_slot,
                limits::UNIT.0,
                limits::UNIT.1,
                0.10,
                "memory.dynamics.fast_weights.eta_slot",
            ),
            mu_slot: clamp_f64(
                cfg.fast_weights.mu_slot,
                limits::UNIT.0,
                limits::UNIT.1,
                0.05,
                "memory.dynamics.fast_weights.mu_slot",
            ),
            alloc_threshold: clamp_f64(
                cfg.fast_weights.alloc_threshold,
                limits::UNIT.0,
                limits::UNIT.1,
                0.65,
                "memory.dynamics.fast_weights.alloc_threshold",
            ),
            gamma_slot: clamp_f64(
                cfg.fast_weights.gamma_slot,
                limits::UNIT.0,
                limits::UNIT.1,
                0.90,
                "memory.dynamics.fast_weights.gamma_slot",
            ),
        };

        let mut theta_max = clamp_f64(
            cfg.surprise.theta_max,
            limits::UNIT.0,
            limits::UNIT.1,
            0.85,
            "memory.dynamics.surprise.theta_max",
        );
        let theta_min = clamp_f64(
            cfg.surprise.theta_min,
            limits::UNIT.0,
            limits::UNIT.1,
            0.45,
            "memory.dynamics.surprise.theta_min",
        );
        if theta_max < theta_min {
            tracing::warn!(
                "memory.dynamics.surprise.theta_max {theta_max} is below theta_min {theta_min}; \
                 raising it to {theta_min}"
            );
            theta_max = theta_min;
        }
        let surprise = SurpriseSettings {
            semantic_weight: clamp_f64(
                cfg.surprise.semantic_weight,
                limits::UNIT.0,
                limits::UNIT.1,
                0.55,
                "memory.dynamics.surprise.semantic_weight",
            ),
            structural_weight: clamp_f64(
                cfg.surprise.structural_weight,
                limits::UNIT.0,
                limits::UNIT.1,
                0.30,
                "memory.dynamics.surprise.structural_weight",
            ),
            ticket_weight: clamp_f64(
                cfg.surprise.ticket_weight,
                limits::UNIT.0,
                limits::UNIT.1,
                0.15,
                "memory.dynamics.surprise.ticket_weight",
            ),
            theta_min,
            theta_max,
            theta_k: clamp_f64(
                cfg.surprise.theta_k,
                limits::THETA_K.0,
                limits::THETA_K.1,
                1.5,
                "memory.dynamics.surprise.theta_k",
            ),
            cold_start_threshold: clamp_f64(
                cfg.surprise.cold_start_threshold,
                limits::UNIT.0,
                limits::UNIT.1,
                0.55,
                "memory.dynamics.surprise.cold_start_threshold",
            ),
            min_members_for_dynamic_threshold: clamp_u32(
                cfg.surprise.min_members_for_dynamic_threshold,
                limits::MIN_MEMBERS.0,
                limits::MIN_MEMBERS.1,
                "memory.dynamics.surprise.min_members_for_dynamic_threshold",
            ) as usize,
        };

        let mut reflection_hard_threshold = clamp_f64(
            cfg.momentum.reflection_hard_threshold,
            limits::UNIT.0,
            limits::UNIT.1,
            0.75,
            "memory.dynamics.momentum.reflection_hard_threshold",
        );
        let reflection_momentum_threshold = clamp_f64(
            cfg.momentum.reflection_momentum_threshold,
            limits::UNIT.0,
            limits::UNIT.1,
            0.65,
            "memory.dynamics.momentum.reflection_momentum_threshold",
        );
        if reflection_hard_threshold < reflection_momentum_threshold {
            tracing::warn!(
                "memory.dynamics.momentum.reflection_hard_threshold \
                 {reflection_hard_threshold} is below reflection_momentum_threshold \
                 {reflection_momentum_threshold}; raising it"
            );
            reflection_hard_threshold = reflection_momentum_threshold;
        }
        let mut reflection_extreme_threshold = clamp_f64(
            cfg.momentum.reflection_extreme_threshold,
            limits::UNIT.0,
            limits::UNIT.1,
            0.90,
            "memory.dynamics.momentum.reflection_extreme_threshold",
        );
        if reflection_extreme_threshold < reflection_hard_threshold {
            tracing::warn!(
                "memory.dynamics.momentum.reflection_extreme_threshold \
                 {reflection_extreme_threshold} is below reflection_hard_threshold \
                 {reflection_hard_threshold}; raising it"
            );
            reflection_extreme_threshold = reflection_hard_threshold;
        }
        let momentum = MomentumSettings {
            gamma_event: clamp_f64(
                cfg.momentum.gamma_event,
                limits::UNIT.0,
                limits::UNIT.1,
                0.75,
                "memory.dynamics.momentum.gamma_event",
            ),
            beta0: clamp_f64(
                cfg.momentum.beta0,
                limits::BETA0.0,
                limits::BETA0.1,
                0.45,
                "memory.dynamics.momentum.beta0",
            ),
            tau_fast_secs: clamp_u64(
                cfg.momentum.tau_fast_secs,
                limits::TAU_SECS.0,
                limits::TAU_SECS.1,
                "memory.dynamics.momentum.tau_fast_secs",
            ),
            tau_medium_secs: clamp_u64(
                cfg.momentum.tau_medium_secs,
                limits::TAU_SECS.0,
                limits::TAU_SECS.1,
                "memory.dynamics.momentum.tau_medium_secs",
            ),
            tau_slow_secs: clamp_u64(
                cfg.momentum.tau_slow_secs,
                limits::TAU_SECS.0,
                limits::TAU_SECS.1,
                "memory.dynamics.momentum.tau_slow_secs",
            ),
            propagation_depth: clamp_u32(
                cfg.momentum.propagation_depth,
                limits::PROPAGATION_DEPTH.0,
                limits::PROPAGATION_DEPTH.1,
                "memory.dynamics.momentum.propagation_depth",
            ) as usize,
            propagation_max_nodes: clamp_u32(
                cfg.momentum.propagation_max_nodes,
                limits::PROPAGATION_NODES.0,
                limits::PROPAGATION_NODES.1,
                "memory.dynamics.momentum.propagation_max_nodes",
            ) as usize,
            propagation_gamma: clamp_f64(
                cfg.momentum.propagation_gamma,
                limits::UNIT.0,
                limits::UNIT.1,
                0.5,
                "memory.dynamics.momentum.propagation_gamma",
            ),
            reflection_momentum_threshold,
            reflection_hard_threshold,
            reflection_extreme_threshold,
        };

        let top_down = TopDownSettings {
            kappa: clamp_f64(
                cfg.top_down.kappa,
                limits::UNIT.0,
                limits::UNIT.1,
                0.8,
                "memory.dynamics.top_down.kappa",
            ),
        };

        let w_min = clamp_f64(
            cfg.synapse.w_min,
            limits::SYNAPSE_WEIGHT.0,
            limits::SYNAPSE_WEIGHT.1,
            0.05,
            "memory.dynamics.synapse.w_min",
        );
        let mut w_max = clamp_f64(
            cfg.synapse.w_max,
            limits::SYNAPSE_WEIGHT.0,
            limits::SYNAPSE_WEIGHT.1,
            2.0,
            "memory.dynamics.synapse.w_max",
        );
        if w_max < w_min {
            tracing::warn!(
                "memory.dynamics.synapse.w_max {w_max} is below w_min {w_min}; raising it to {w_min}"
            );
            w_max = w_min;
        }
        let synapse = SynapseSettings {
            lambda_base: clamp_f64(
                cfg.synapse.lambda_base,
                limits::UNIT.0,
                limits::UNIT.1,
                0.02,
                "memory.dynamics.synapse.lambda_base",
            ),
            lambda_g: clamp_f64(
                cfg.synapse.lambda_g,
                limits::UNIT.0,
                limits::UNIT.1,
                0.002,
                "memory.dynamics.synapse.lambda_g",
            ),
            glial_boost_distinct_session: clamp_f64(
                cfg.synapse.glial_boost_distinct_session,
                limits::UNIT.0,
                limits::UNIT.1,
                0.25,
                "memory.dynamics.synapse.glial_boost_distinct_session",
            ),
            glial_boost_same_session: clamp_f64(
                cfg.synapse.glial_boost_same_session,
                limits::UNIT.0,
                limits::UNIT.1,
                0.05,
                "memory.dynamics.synapse.glial_boost_same_session",
            ),
            w_min,
            w_max,
        };

        let mut medium_floor = clamp_f64(
            cfg.decay.tier_floor.medium,
            limits::UNIT.0,
            limits::UNIT.1,
            0.20,
            "memory.dynamics.decay.tier_floor.medium",
        );
        let fast_floor = clamp_f64(
            cfg.decay.tier_floor.fast,
            limits::UNIT.0,
            limits::UNIT.1,
            0.05,
            "memory.dynamics.decay.tier_floor.fast",
        );
        if medium_floor < fast_floor {
            tracing::warn!(
                "memory.dynamics.decay.tier_floor.medium {medium_floor} is below fast \
                 {fast_floor}; raising it"
            );
            medium_floor = fast_floor;
        }
        let mut slow_floor = clamp_f64(
            cfg.decay.tier_floor.slow,
            limits::UNIT.0,
            limits::UNIT.1,
            0.60,
            "memory.dynamics.decay.tier_floor.slow",
        );
        if slow_floor < medium_floor {
            tracing::warn!(
                "memory.dynamics.decay.tier_floor.slow {slow_floor} is below medium \
                 {medium_floor}; raising it"
            );
            slow_floor = medium_floor;
        }
        let decay = DecaySettings {
            default_rate: clamp_f64(
                cfg.decay.default_rate,
                limits::UNIT.0,
                limits::UNIT.1,
                0.02,
                "memory.dynamics.decay.default_rate",
            ),
            access_boost: clamp_f64(
                cfg.decay.access_boost,
                limits::BETA0.0,
                limits::BETA0.1,
                0.15,
                "memory.dynamics.decay.access_boost",
            ),
            structural_changed_factor: clamp_f64(
                cfg.decay.structural_changed_factor,
                limits::UNIT.0,
                limits::UNIT.1,
                0.25,
                "memory.dynamics.decay.structural_changed_factor",
            ),
            structural_deleted_factor: clamp_f64(
                cfg.decay.structural_deleted_factor,
                limits::UNIT.0,
                limits::UNIT.1,
                0.0,
                "memory.dynamics.decay.structural_deleted_factor",
            ),
            structural_unknown_factor: clamp_f64(
                cfg.decay.structural_unknown_factor,
                limits::UNIT.0,
                limits::UNIT.1,
                0.75,
                "memory.dynamics.decay.structural_unknown_factor",
            ),
            min_weight: clamp_f64(
                cfg.decay.min_weight,
                limits::UNIT.0,
                limits::UNIT.1,
                0.15,
                "memory.dynamics.decay.min_weight",
            ),
            tier_floor: TierFloorSettings {
                fast: fast_floor,
                medium: medium_floor,
                slow: slow_floor,
            },
        };

        let promotion_criteria = PromotionSettings {
            min_sessions: clamp_u32(
                cfg.promotion.min_sessions,
                limits::MIN_SESSIONS.0,
                limits::MIN_SESSIONS.1,
                "memory.dynamics.promotion.min_sessions",
            ) as usize,
            min_anchors: clamp_u32(
                cfg.promotion.min_anchors,
                limits::MIN_SESSIONS.0,
                limits::MIN_SESSIONS.1,
                "memory.dynamics.promotion.min_anchors",
            ) as usize,
            min_access_count: clamp_u32(
                cfg.promotion.min_access_count,
                limits::MIN_ACCESS_COUNT.0,
                limits::MIN_ACCESS_COUNT.1,
                "memory.dynamics.promotion.min_access_count",
            ) as usize,
            min_glial_trace: clamp_f64(
                cfg.promotion.min_glial_trace,
                limits::UNIT.0,
                limits::UNIT.1,
                0.50,
                "memory.dynamics.promotion.min_glial_trace",
            ),
            min_confidence: clamp_f64(
                cfg.promotion.min_confidence,
                limits::UNIT.0,
                limits::UNIT.1,
                0.75,
                "memory.dynamics.promotion.min_confidence",
            ),
            residual_surprise_max: clamp_f64(
                cfg.promotion.residual_surprise_max,
                limits::UNIT.0,
                limits::UNIT.1,
                0.35,
                "memory.dynamics.promotion.residual_surprise_max",
            ),
            residual_gamma: clamp_f64(
                cfg.promotion.residual_gamma,
                limits::UNIT.0,
                limits::UNIT.1,
                0.8,
                "memory.dynamics.promotion.residual_gamma",
            ),
            slow_pass_interval_secs: clamp_u64(
                cfg.promotion.slow_pass_interval_secs,
                limits::SLOW_PASS_SECS.0,
                limits::SLOW_PASS_SECS.1,
                "memory.dynamics.promotion.slow_pass_interval_secs",
            ),
        };

        let buffer = BufferSettings {
            flush_interval_secs: clamp_u64(
                cfg.buffer.flush_interval_secs,
                limits::FLUSH_INTERVAL_SECS.0,
                limits::FLUSH_INTERVAL_SECS.1,
                "memory.dynamics.buffer.flush_interval_secs",
            ),
            flush_entries: clamp_u32(
                cfg.buffer.flush_entries,
                limits::FLUSH_ENTRIES.0,
                limits::FLUSH_ENTRIES.1,
                "memory.dynamics.buffer.flush_entries",
            ) as usize,
        };

        let access_log = AccessLogSettings {
            enabled: cfg.access_log.enabled,
            top_hits: clamp_u32(
                cfg.access_log.top_hits,
                limits::TOP_HITS.0,
                limits::TOP_HITS.1,
                "memory.dynamics.access_log.top_hits",
            ) as usize,
            retention_days: clamp_u32(
                cfg.access_log.retention_days,
                limits::RETENTION_DAYS.0,
                limits::RETENTION_DAYS.1,
                "memory.dynamics.access_log.retention_days",
            ),
        };

        let reflection = ReflectionSettings {
            cooldown_secs: clamp_u64(
                cfg.reflection.cooldown_secs,
                limits::COOLDOWN_SECS.0,
                limits::COOLDOWN_SECS.1,
                "memory.dynamics.reflection.cooldown_secs",
            ),
            max_tasks_per_project: clamp_u32(
                cfg.reflection.max_tasks_per_project,
                limits::MAX_TASKS.0,
                limits::MAX_TASKS.1,
                "memory.dynamics.reflection.max_tasks_per_project",
            ) as usize,
        };

        let payload_budget = PayloadBudgetSettings {
            session_context_max_tokens: clamp_u32(
                cfg.payload_budget.session_context_max_tokens,
                limits::PAYLOAD_TOKENS.0,
                limits::PAYLOAD_TOKENS.1,
                "memory.dynamics.payload_budget.session_context_max_tokens",
            ) as usize,
            memory_search_max_tokens: clamp_u32(
                cfg.payload_budget.memory_search_max_tokens,
                limits::PAYLOAD_TOKENS.0,
                limits::PAYLOAD_TOKENS.1,
                "memory.dynamics.payload_budget.memory_search_max_tokens",
            ) as usize,
            memory_expand_max_tokens: clamp_u32(
                cfg.payload_budget.memory_expand_max_tokens,
                limits::PAYLOAD_TOKENS.0,
                limits::PAYLOAD_TOKENS.1,
                "memory.dynamics.payload_budget.memory_expand_max_tokens",
            ) as usize,
            fixed_sections_max_tokens: clamp_u32(
                cfg.payload_budget.fixed_sections_max_tokens,
                limits::FIXED_SECTIONS_TOKENS.0,
                limits::FIXED_SECTIONS_TOKENS.1,
                "memory.dynamics.payload_budget.fixed_sections_max_tokens",
            ) as usize,
        };

        DynamicsSettings {
            enabled: cfg.enabled,
            mode,
            ingest: cfg.ingest.enabled,
            retrieval: cfg.retrieval.enabled,
            promotion: cfg.promotion.enabled,
            decay_sweep: cfg.decay_sweep.enabled,
            fast_weights,
            surprise,
            momentum,
            top_down,
            synapse,
            decay,
            promotion_criteria,
            buffer,
            access_log,
            reflection,
            payload_budget,
        }
    }

    /// `true` only when the master flag is on and `mode` is not `off`.
    pub fn is_active(&self) -> bool {
        self.enabled && self.mode != DynamicsMode::Off
    }

    /// `true` when the shadow rollout is active (compute + log, never apply).
    pub fn is_shadow(&self) -> bool {
        self.is_active() && self.mode == DynamicsMode::Shadow
    }

    /// `true` when dynamics may write (`enabled` + `mode=enforce`).
    pub fn is_enforce(&self) -> bool {
        self.is_active() && self.mode == DynamicsMode::Enforce
    }

    /// Shadow log helper: emits one `dynamics_shadow` debug line **only** when
    /// the shadow rollout is active. It never changes ranking and never writes
    /// to the database.
    pub fn log_shadow(
        &self,
        project: &str,
        anchor_kind: &str,
        surprise: f64,
        momentum: f64,
        threshold: f64,
        decision: &str,
    ) {
        if !self.is_shadow() {
            return;
        }
        log_shadow(
            project,
            anchor_kind,
            surprise,
            momentum,
            threshold,
            decision,
        );
    }
}

/// Emits the `dynamics_shadow` debug line. Private on purpose: callers must
/// gate on [`DynamicsSettings::is_shadow`] / [`DynamicsGate::shadow`], which
/// are the only public entry points. A future wave that needs a context-only
/// logger should add a gated wrapper, not call this directly.
fn log_shadow(
    project: &str,
    anchor_kind: &str,
    surprise: f64,
    momentum: f64,
    threshold: f64,
    decision: &str,
) {
    tracing::debug!(
        target: DYNAMICS_SHADOW_TARGET,
        project,
        anchor_kind,
        surprise,
        momentum,
        threshold,
        decision,
        "memory dynamics shadow evaluation"
    );
}

/// Single decision point for dynamics call sites (WQ-9 `T0.2`).
///
/// Holds a clone of the resolved settings; [`DynamicsGate::evaluate`] is the
/// only place that maps the flag/mode pair to an action. With
/// `enabled=false` every predicate is `false` and `evaluate()` returns
/// [`DynamicsDecision::Disabled`], so call sites stay no-ops.
#[derive(Debug, Clone, PartialEq)]
pub struct DynamicsGate {
    settings: DynamicsSettings,
}

impl Default for DynamicsGate {
    fn default() -> Self {
        DynamicsGate::new(&DynamicsSettings::default())
    }
}

impl DynamicsGate {
    pub fn new(settings: &DynamicsSettings) -> Self {
        DynamicsGate {
            settings: settings.clone(),
        }
    }

    /// Resolved settings behind the gate.
    pub fn settings(&self) -> &DynamicsSettings {
        &self.settings
    }

    /// Master flag on and mode not `off`.
    pub fn enabled(&self) -> bool {
        self.settings.is_active()
    }

    /// Shadow rollout active (compute + log, never apply).
    pub fn shadow(&self) -> bool {
        self.settings.is_shadow()
    }

    /// Enforce rollout active (apply).
    pub fn enforce(&self) -> bool {
        self.settings.is_enforce()
    }

    /// Maps the flag/mode pair to the action a call site may take.
    pub fn evaluate(&self) -> DynamicsDecision {
        if !self.settings.enabled {
            DynamicsDecision::Disabled
        } else {
            match self.settings.mode {
                DynamicsMode::Off => DynamicsDecision::Disabled,
                DynamicsMode::Shadow => DynamicsDecision::Shadow,
                DynamicsMode::Enforce => DynamicsDecision::Apply,
            }
        }
    }

    /// Shadow log helper (no-op outside `mode=shadow`).
    pub fn log_shadow(
        &self,
        project: &str,
        anchor_kind: &str,
        surprise: f64,
        momentum: f64,
        threshold: f64,
        decision: &str,
    ) {
        self.settings.log_shadow(
            project,
            anchor_kind,
            surprise,
            momentum,
            threshold,
            decision,
        );
    }
}

fn clamp_f64(value: f64, min: f64, max: f64, default: f64, key: &str) -> f64 {
    if !value.is_finite() {
        tracing::warn!("{key} {value} is not finite; using {default}");
        return default;
    }
    let clamped = value.clamp(min, max);
    if clamped != value {
        tracing::warn!("{key} {value} clamped to {clamped} (allowed {min}..={max})");
    }
    clamped
}

fn clamp_u32(value: u32, min: u32, max: u32, key: &str) -> u32 {
    let clamped = value.clamp(min, max);
    if clamped != value {
        tracing::warn!("{key} {value} clamped to {clamped} (allowed {min}..={max})");
    }
    clamped
}

fn clamp_u64(value: u64, min: u64, max: u64, key: &str) -> u64 {
    let clamped = value.clamp(min, max);
    if clamped != value {
        tracing::warn!("{key} {value} clamped to {clamped} (allowed {min}..={max})");
    }
    clamped
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibis_core::config::{
        MemoryDynamicsFastWeightsConfig, MemoryDynamicsMomentumConfig,
        MemoryDynamicsPromotionConfig, MemoryDynamicsSubsystemConfig, MemoryDynamicsSurpriseConfig,
        MemoryDynamicsSynapseConfig,
    };

    #[test]
    fn defaults_match_the_spec_and_are_in_shadow() {
        let settings = DynamicsSettings::default();
        // WQ-12 T0.1: master flag on in shadow; every subsystem below stays
        // off, so the default ranking is unchanged.
        assert!(settings.enabled);
        assert_eq!(settings.mode, DynamicsMode::Shadow);
        assert!(!settings.ingest);
        assert!(!settings.retrieval);
        assert!(!settings.promotion);
        assert!(!settings.decay_sweep);
        assert_eq!(settings.fast_weights.slots, 16);
        assert_eq!(settings.fast_weights.tau_attn, 0.15);
        assert_eq!(settings.surprise.theta_min, 0.45);
        assert_eq!(settings.surprise.theta_max, 0.85);
        assert_eq!(settings.momentum.tau_fast_secs, 21_600);
        assert_eq!(settings.momentum.tau_medium_secs, 259_200);
        assert_eq!(settings.momentum.tau_slow_secs, 2_592_000);
        assert_eq!(settings.top_down.kappa, 0.8);
        assert_eq!(settings.synapse.w_min, 0.05);
        assert_eq!(settings.synapse.w_max, 2.0);
        assert_eq!(settings.decay.tier_floor.slow, 0.60);
        assert_eq!(settings.promotion_criteria.slow_pass_interval_secs, 604_800);
        assert_eq!(settings.buffer.flush_entries, 256);
        assert!(settings.access_log.enabled);
        assert_eq!(settings.reflection.cooldown_secs, 600);
        assert_eq!(settings.payload_budget.session_context_max_tokens, 4000);
        assert_eq!(settings.payload_budget.fixed_sections_max_tokens, 1500);
        assert!(settings.is_active());
        assert!(settings.is_shadow());
        assert!(!settings.is_enforce());
    }

    #[test]
    fn enabled_false_makes_every_dynamics_method_a_noop() {
        let cfg = ibis_core::config::MemoryDynamicsConfig {
            enabled: false,
            mode: "enforce".to_string(),
            ingest: MemoryDynamicsSubsystemConfig { enabled: true },
            retrieval: MemoryDynamicsSubsystemConfig { enabled: true },
            promotion: MemoryDynamicsPromotionConfig {
                enabled: true,
                ..Default::default()
            },
            decay_sweep: MemoryDynamicsSubsystemConfig { enabled: true },
            ..Default::default()
        };
        let settings = DynamicsSettings::from_config(&cfg);
        assert!(!settings.is_active());
        assert!(!settings.is_shadow());
        assert!(!settings.is_enforce());

        let gate = DynamicsGate::new(&settings);
        assert!(!gate.enabled());
        assert!(!gate.shadow());
        assert!(!gate.enforce());
        assert_eq!(gate.evaluate(), DynamicsDecision::Disabled);
        // Must not panic and must not log outside shadow.
        gate.log_shadow("p", "memory", 0.9, 0.9, 0.55, "would-reflect");
    }

    #[test]
    fn mode_off_is_disabled_even_when_enabled() {
        let cfg = ibis_core::config::MemoryDynamicsConfig {
            enabled: true,
            mode: "off".to_string(),
            ..Default::default()
        };
        let gate = DynamicsGate::new(&DynamicsSettings::from_config(&cfg));
        assert!(!gate.enabled());
        assert_eq!(gate.evaluate(), DynamicsDecision::Disabled);
    }

    #[test]
    fn shadow_mode_never_applies() {
        let cfg = ibis_core::config::MemoryDynamicsConfig {
            enabled: true,
            mode: "shadow".to_string(),
            ..Default::default()
        };
        let gate = DynamicsGate::new(&DynamicsSettings::from_config(&cfg));
        assert!(gate.enabled());
        assert!(gate.shadow());
        assert!(!gate.enforce());
        assert_eq!(gate.evaluate(), DynamicsDecision::Shadow);
    }

    #[test]
    fn enforce_mode_applies() {
        let cfg = ibis_core::config::MemoryDynamicsConfig {
            enabled: true,
            mode: "ENFORCE".to_string(),
            ..Default::default()
        };
        let gate = DynamicsGate::new(&DynamicsSettings::from_config(&cfg));
        assert!(gate.enforce());
        assert_eq!(gate.evaluate(), DynamicsDecision::Apply);
    }

    #[test]
    fn mode_parse_aliases() {
        assert_eq!(DynamicsMode::resolve(""), DynamicsMode::Shadow);
        assert_eq!(DynamicsMode::parse(" Off "), Some(DynamicsMode::Off));
    }

    /// Minimal warning capture: asserts the unknown-mode fallback actually
    /// logs (no extra dev-dependency).
    #[derive(Clone, Default)]
    struct WarningCapture(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl tracing::Subscriber for WarningCapture {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            struct Message(String);
            impl tracing::field::Visit for Message {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" {
                        self.0 = format!("{value:?}");
                    }
                }
            }
            let mut message = Message(String::new());
            event.record(&mut message);
            self.0.lock().unwrap().push(message.0);
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    #[test]
    fn unknown_mode_emits_a_warning() {
        let capture = WarningCapture::default();
        let subscriber = capture.clone();
        tracing::subscriber::with_default(subscriber, || {
            // The callsite interest cache is global; another parallel test may
            // have disabled this callsite under a different subscriber. Force
            // a rebuild so the capture sees the WARN deterministically.
            tracing::callsite::rebuild_interest_cache();
            let cfg = ibis_core::config::MemoryDynamicsConfig {
                enabled: true,
                mode: "banana".to_string(),
                ..Default::default()
            };
            assert_eq!(
                DynamicsSettings::from_config(&cfg).mode,
                DynamicsMode::Shadow
            );
        });
        let warnings = capture.0.lock().unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("memory.dynamics.mode") && w.contains("banana")),
            "expected an unknown-mode warning, got {warnings:?}"
        );
    }

    #[test]
    fn numeric_values_are_clamped_to_sane_ranges() {
        let mut cfg = ibis_core::config::MemoryDynamicsConfig::default();
        cfg.fast_weights.slots = 0;
        cfg.fast_weights.tau_attn = 0.0;
        cfg.fast_weights.gamma_slot = 2.0;
        cfg.surprise.min_members_for_dynamic_threshold = 1;
        cfg.momentum.propagation_depth = 99;
        cfg.momentum.tau_fast_secs = 0;
        cfg.synapse.w_min = 5.0;
        cfg.synapse.w_max = 1.0;
        cfg.decay.tier_floor.medium = 0.01;
        cfg.decay.tier_floor.slow = 0.02;
        cfg.buffer.flush_interval_secs = 0;
        cfg.access_log.retention_days = 0;
        cfg.payload_budget.memory_search_max_tokens = 1;
        cfg.payload_budget.fixed_sections_max_tokens = 1;

        let settings = DynamicsSettings::from_config(&cfg);
        assert_eq!(settings.fast_weights.slots, 1);
        assert_eq!(settings.fast_weights.tau_attn, 0.01);
        assert_eq!(settings.fast_weights.gamma_slot, 1.0);
        assert_eq!(settings.surprise.min_members_for_dynamic_threshold, 2);
        assert_eq!(settings.momentum.propagation_depth, 8);
        assert_eq!(settings.momentum.tau_fast_secs, 1);
        assert_eq!(settings.synapse.w_min, 5.0);
        assert_eq!(settings.synapse.w_max, 5.0, "w_max is raised to w_min");
        assert_eq!(settings.decay.tier_floor.medium, 0.05);
        assert_eq!(settings.decay.tier_floor.slow, 0.05);
        assert_eq!(settings.buffer.flush_interval_secs, 1);
        assert_eq!(settings.access_log.retention_days, 1);
        assert_eq!(settings.payload_budget.memory_search_max_tokens, 128);
        assert_eq!(settings.payload_budget.fixed_sections_max_tokens, 128);
    }

    #[test]
    fn fixed_sections_cap_is_clamped_to_its_sane_range() {
        let mut cfg = ibis_core::config::MemoryDynamicsConfig::default();
        cfg.payload_budget.fixed_sections_max_tokens = 0;
        assert_eq!(
            DynamicsSettings::from_config(&cfg)
                .payload_budget
                .fixed_sections_max_tokens,
            limits::FIXED_SECTIONS_TOKENS.0 as usize
        );

        cfg.payload_budget.fixed_sections_max_tokens = 1_000_000;
        assert_eq!(
            DynamicsSettings::from_config(&cfg)
                .payload_budget
                .fixed_sections_max_tokens,
            limits::FIXED_SECTIONS_TOKENS.1 as usize
        );

        cfg.payload_budget.fixed_sections_max_tokens = 900;
        assert_eq!(
            DynamicsSettings::from_config(&cfg)
                .payload_budget
                .fixed_sections_max_tokens,
            900
        );
    }

    #[test]
    fn ordering_constraints_are_repaired() {
        let mut cfg = ibis_core::config::MemoryDynamicsConfig::default();
        cfg.surprise.theta_min = 0.9;
        cfg.surprise.theta_max = 0.2;
        cfg.momentum.reflection_momentum_threshold = 0.9;
        cfg.momentum.reflection_hard_threshold = 0.5;
        cfg.momentum.reflection_extreme_threshold = 0.1;
        let settings = DynamicsSettings::from_config(&cfg);
        assert_eq!(settings.surprise.theta_max, 0.9);
        assert_eq!(settings.momentum.reflection_hard_threshold, 0.9);
        assert_eq!(settings.momentum.reflection_extreme_threshold, 0.9);
    }

    #[test]
    fn non_finite_values_fall_back_to_defaults() {
        let mut cfg = ibis_core::config::MemoryDynamicsConfig::default();
        cfg.fast_weights.tau_attn = f64::NAN;
        cfg.surprise.semantic_weight = f64::INFINITY;
        let settings = DynamicsSettings::from_config(&cfg);
        assert_eq!(settings.fast_weights.tau_attn, 0.15);
        assert_eq!(settings.surprise.semantic_weight, 0.55);
    }

    #[test]
    fn from_config_preserves_explicit_values() {
        let cfg = MemoryDynamicsConfig {
            fast_weights: MemoryDynamicsFastWeightsConfig {
                slots: 32,
                ..Default::default()
            },
            surprise: MemoryDynamicsSurpriseConfig {
                semantic_weight: 0.7,
                ..Default::default()
            },
            momentum: MemoryDynamicsMomentumConfig {
                propagation_depth: 3,
                ..Default::default()
            },
            synapse: MemoryDynamicsSynapseConfig {
                w_max: 1.5,
                ..Default::default()
            },
            ..Default::default()
        };
        let settings = DynamicsSettings::from_config(&cfg);
        assert_eq!(settings.fast_weights.slots, 32);
        assert_eq!(settings.surprise.semantic_weight, 0.7);
        assert_eq!(settings.momentum.propagation_depth, 3);
        assert_eq!(settings.synapse.w_max, 1.5);
    }

    #[test]
    fn slots_roundtrip_flat_k_by_dim() {
        let slots = vec![vec![0.1, 0.2, 0.3], vec![0.4, 0.5, 0.6]];
        let flat = encode_slots(&slots, 3).expect("encode");
        assert_eq!(flat, vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6]);
        assert_eq!(decode_slots(&flat, 3).expect("decode"), slots);
        // A new cluster has no slots; an empty flat array is a valid state.
        assert!(decode_slots(&[], 3).expect("empty").is_empty());
        assert!(encode_slots(&[], 3).expect("empty").is_empty());
    }

    #[test]
    fn slots_reject_dimension_mismatches() {
        assert!(encode_slots(&[vec![1.0, 2.0]], 3).is_err());
        assert!(encode_slots(&[vec![1.0]], 0).is_err());
        assert!(decode_slots(&[1.0, 2.0, 3.0, 4.0], 3).is_err());
        assert!(decode_slots(&[], 0).is_err());
    }

    #[test]
    fn cluster_slots_decode_absent_and_present_state() {
        use ibis_db::value::{Object, RecordId, SurrealValue, Value};

        fn cluster_row(slots: Option<Value>) -> MemoryClusterRow {
            let mut object = Object::new();
            object.insert(
                "id".to_string(),
                Value::RecordId(RecordId::new("memory_cluster", "c1")),
            );
            if let Some(slots) = slots {
                object.insert("slots".to_string(), slots);
            }
            MemoryClusterRow::from_value(Value::Object(object)).expect("cluster row")
        }

        let row = cluster_row(Some(Value::from_t(vec![
            Value::from_t(0.1f64),
            Value::from_t(0.2f64),
            Value::from_t(0.3f64),
            Value::from_t(0.4f64),
        ])));
        assert_eq!(
            decode_cluster_slots(&row, 2).expect("slots"),
            vec![vec![0.1, 0.2], vec![0.3, 0.4]]
        );
        assert_eq!(row.slot_count(2), Some(2));

        let empty = cluster_row(None);
        assert!(decode_cluster_slots(&empty, 768)
            .expect("absent slots")
            .is_empty());
        assert_eq!(empty.slot_count(768), None);
    }
}
