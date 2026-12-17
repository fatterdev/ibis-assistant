//! Tier defaults and invariance-based promotion (`T4.1`, spec §2.3.5/§2.4).
//!
//! Pure and deterministic: the writer (`add.rs`) asks for the default tier /
//! pin / decay rate of a new memory, and the weekly pass (`promotion.rs`) asks
//! [`promotion_decision`] whether a `medium` memory has accumulated enough
//! cross-context evidence to become `slow`.
//!
//! There is **no calendar rule**: age never promotes a memory. The score is
//! the §2.3.5 weighted sum of distinct sessions, distinct structural anchors,
//! residual stability and confidence; the gates are explicit and conservative.
//! `rule`/`constraint` (and critical `gotcha`, and git-owned claims) are pinned
//! at creation. A promotion only writes the DB marker — it never commits a
//! claim file (the git store stays an explicit owner action).

use ibis_db::tables::MemoryTier;

use super::PromotionSettings;

/// Kinds eligible for medium → slow promotion (spec §2.3.5, gate 5).
pub const PROMOTION_KINDS: [&str; 6] =
    ["decision", "fix", "constraint", "rule", "gotcha", "design"];

/// Default tier of a new memory by kind: observations enter the fast loop,
/// rules/constraints are invariants (slow), everything else is medium.
pub fn default_tier(kind: &str) -> MemoryTier {
    match kind.trim().to_lowercase().as_str() {
        "observation" => MemoryTier::Fast,
        "rule" | "constraint" => MemoryTier::Slow,
        _ => MemoryTier::Medium,
    }
}

/// Default tier of a new memory by kind **and store**: a git-owned claim is a
/// slow invariant by definition (the repo is the source of truth), so it can
/// never be born fast/medium and later rely on the promotion pass.
pub fn default_tier_for(kind: &str, store: &str) -> MemoryTier {
    if store.trim().eq_ignore_ascii_case(crate::memory::STORE_GIT) {
        MemoryTier::Slow
    } else {
        default_tier(kind)
    }
}

/// Default decay rate of a tier: fast 0.10/day, medium 0.02/day, slow
/// 0.002/day (the same values migration 1 backfills).
pub fn default_decay_rate(tier: MemoryTier) -> f64 {
    match tier {
        MemoryTier::Fast => 0.10,
        MemoryTier::Medium => 0.02,
        MemoryTier::Slow => 0.002,
    }
}

/// Pinned by default: rules and constraints (invariants), critical gotchas,
/// and git-owned claims (the repo is the source of truth).
pub fn default_pinned(kind: &str, store: &str, details: Option<&serde_json::Value>) -> bool {
    let kind = kind.trim().to_lowercase();
    if matches!(kind.as_str(), "rule" | "constraint") {
        return true;
    }
    if store.trim().eq_ignore_ascii_case(crate::memory::STORE_GIT) {
        return true;
    }
    kind == "gotcha"
        && details
            .and_then(|details| details.get("severity"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|severity| severity.trim().eq_ignore_ascii_case("critical"))
}

/// The evidence one candidate accumulated since it was written.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InvarInput {
    pub distinct_sessions: usize,
    pub distinct_anchors: usize,
    pub access_count: usize,
    pub glial_trace_mean: f64,
    pub residual_surprise: f64,
    pub confidence: f64,
    /// A pinned row is already fully weighted (`effective = 1.0`); promotion
    /// must never rewrite its tier behind the owner's back.
    pub pinned: bool,
}

/// `invar_score = 0.35·min(sessions/2,1) + 0.30·min(anchors/2,1) +
/// 0.20·(1−residual_surprise) + 0.15·confidence` (§2.3.5).
pub fn invar_score(input: &InvarInput) -> f64 {
    let sessions = (input.distinct_sessions as f64 / 2.0).min(1.0);
    let anchors = (input.distinct_anchors as f64 / 2.0).min(1.0);
    // A non-finite residual is conservative: no stability credit.
    let stability = if input.residual_surprise.is_finite() {
        (1.0 - finite_unit(input.residual_surprise)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let confidence = finite_unit(input.confidence);
    let score = 0.35 * sessions + 0.30 * anchors + 0.20 * stability + 0.15 * confidence;
    if score.is_finite() {
        score.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Normalises a gate input to `[0, 1]`; non-finite values are conservative.
/// `pub(super)` so the promotion domain's tension test uses the exact same
/// boundary as [`promotion_decision`].
pub(super) fn finite_unit(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Why a candidate was or was not promoted (kept for logs/evidence).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromotionGate {
    Promoted,
    NotMedium,
    Pinned,
    NotCurrent,
    KindIneligible,
    NotEnoughSessions,
    NotEnoughAnchors,
    ResidualSurprise,
    LowConfidence,
}

impl PromotionGate {
    pub fn as_str(self) -> &'static str {
        match self {
            PromotionGate::Promoted => "promoted",
            PromotionGate::NotMedium => "not_medium",
            PromotionGate::Pinned => "pinned",
            PromotionGate::NotCurrent => "not_current",
            PromotionGate::KindIneligible => "kind_ineligible",
            PromotionGate::NotEnoughSessions => "not_enough_sessions",
            PromotionGate::NotEnoughAnchors => "not_enough_anchors",
            PromotionGate::ResidualSurprise => "residual_surprise",
            PromotionGate::LowConfidence => "low_confidence",
        }
    }
}

/// One promotion decision.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PromotionDecision {
    pub promote: bool,
    pub score: f64,
    pub gate: PromotionGate,
}

/// Applies every §2.3.5 gate. `tier`/`status`/`kind` are the row's current
/// values; only `medium`/`current`/eligible kinds can promote. Pinned rows are
/// skipped as a safety rule (they are already fully weighted).
pub fn promotion_decision(
    tier: MemoryTier,
    status: &str,
    kind: &str,
    input: &InvarInput,
    criteria: &PromotionSettings,
) -> PromotionDecision {
    let score = invar_score(input);
    let gate = if tier != MemoryTier::Medium {
        PromotionGate::NotMedium
    } else if input.pinned {
        PromotionGate::Pinned
    } else if !status.trim().is_empty() && !status.trim().eq_ignore_ascii_case("current") {
        PromotionGate::NotCurrent
    } else if !PROMOTION_KINDS
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(kind.trim()))
    {
        PromotionGate::KindIneligible
    } else if input.distinct_sessions < criteria.min_sessions.max(1) {
        PromotionGate::NotEnoughSessions
    } else {
        let anchors_ok = input.distinct_anchors >= criteria.min_anchors.max(1);
        let glial_ok = input.access_count >= criteria.min_access_count.max(1)
            && finite_unit(input.glial_trace_mean) >= finite_unit(criteria.min_glial_trace);
        if !anchors_ok && !glial_ok {
            PromotionGate::NotEnoughAnchors
        } else if !input.residual_surprise.is_finite()
            || finite_unit(input.residual_surprise) > finite_unit(criteria.residual_surprise_max)
        {
            PromotionGate::ResidualSurprise
        } else if finite_unit(input.confidence) < finite_unit(criteria.min_confidence) {
            PromotionGate::LowConfidence
        } else {
            PromotionGate::Promoted
        }
    };
    PromotionDecision {
        promote: gate == PromotionGate::Promoted,
        score,
        gate,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn criteria() -> PromotionSettings {
        PromotionSettings {
            min_sessions: 2,
            min_anchors: 2,
            min_access_count: 4,
            min_glial_trace: 0.50,
            min_confidence: 0.75,
            residual_surprise_max: 0.35,
            residual_gamma: 0.8,
            slow_pass_interval_secs: 604_800,
        }
    }

    fn evidence() -> InvarInput {
        InvarInput {
            distinct_sessions: 2,
            distinct_anchors: 2,
            access_count: 0,
            glial_trace_mean: 0.0,
            residual_surprise: 0.20,
            confidence: 0.90,
            pinned: false,
        }
    }

    #[test]
    fn tier_defaults_match_the_spec() {
        assert_eq!(default_tier("observation"), MemoryTier::Fast);
        assert_eq!(default_tier("rule"), MemoryTier::Slow);
        assert_eq!(default_tier("constraint"), MemoryTier::Slow);
        assert_eq!(default_tier("decision"), MemoryTier::Medium);
        assert_eq!(default_tier("fact"), MemoryTier::Medium);
        assert_eq!(default_tier(""), MemoryTier::Medium);
        assert_eq!(default_tier_for("decision", "git"), MemoryTier::Slow);
        assert_eq!(default_tier_for("decision", "surreal"), MemoryTier::Medium);
        assert_eq!(default_decay_rate(MemoryTier::Fast), 0.10);
        assert_eq!(default_decay_rate(MemoryTier::Medium), 0.02);
        assert_eq!(default_decay_rate(MemoryTier::Slow), 0.002);
    }

    #[test]
    fn pinned_defaults_cover_invariants_git_and_critical_gotchas() {
        assert!(default_pinned("rule", "surreal", None));
        assert!(default_pinned("constraint", "", None));
        assert!(default_pinned("fact", "git", None));
        assert!(default_pinned(
            "gotcha",
            "",
            Some(&serde_json::json!({"severity": "critical"}))
        ));
        assert!(!default_pinned(
            "gotcha",
            "",
            Some(&serde_json::json!({"severity": "low"}))
        ));
        assert!(!default_pinned("fact", "", None));
    }

    #[test]
    fn invar_score_is_the_weighted_sum() {
        let input = InvarInput {
            distinct_sessions: 2,
            distinct_anchors: 2,
            access_count: 0,
            glial_trace_mean: 0.0,
            residual_surprise: 0.0,
            confidence: 1.0,
            pinned: false,
        };
        assert!((invar_score(&input) - 1.0).abs() < 1e-12);
        let zero = InvarInput {
            distinct_sessions: 0,
            distinct_anchors: 0,
            access_count: 0,
            glial_trace_mean: 0.0,
            residual_surprise: 1.0,
            confidence: 0.0,
            pinned: false,
        };
        assert_eq!(invar_score(&zero), 0.0);
    }

    #[test]
    fn promotion_requires_every_gate() {
        let criteria = criteria();
        let input = evidence();
        assert!(
            promotion_decision(MemoryTier::Medium, "current", "decision", &input, &criteria)
                .promote
        );

        let mut not_sessions = input;
        not_sessions.distinct_sessions = 1;
        assert_eq!(
            promotion_decision(
                MemoryTier::Medium,
                "current",
                "decision",
                &not_sessions,
                &criteria
            )
            .gate,
            PromotionGate::NotEnoughSessions
        );

        let mut not_anchors = input;
        not_anchors.distinct_anchors = 1;
        assert_eq!(
            promotion_decision(
                MemoryTier::Medium,
                "current",
                "decision",
                &not_anchors,
                &criteria
            )
            .gate,
            PromotionGate::NotEnoughAnchors
        );
        // Access + glial is the alternative branch for the anchor gate.
        not_anchors.access_count = 4;
        not_anchors.glial_trace_mean = 0.5;
        assert!(
            promotion_decision(
                MemoryTier::Medium,
                "current",
                "decision",
                &not_anchors,
                &criteria
            )
            .promote
        );
        // ... but access alone is not enough.
        not_anchors.access_count = 3;
        assert_eq!(
            promotion_decision(
                MemoryTier::Medium,
                "current",
                "decision",
                &not_anchors,
                &criteria
            )
            .gate,
            PromotionGate::NotEnoughAnchors
        );

        let mut surprise = input;
        surprise.residual_surprise = 0.36;
        assert_eq!(
            promotion_decision(
                MemoryTier::Medium,
                "current",
                "decision",
                &surprise,
                &criteria
            )
            .gate,
            PromotionGate::ResidualSurprise
        );

        let mut confidence = input;
        confidence.confidence = 0.74;
        assert_eq!(
            promotion_decision(
                MemoryTier::Medium,
                "current",
                "decision",
                &confidence,
                &criteria
            )
            .gate,
            PromotionGate::LowConfidence
        );
    }

    #[test]
    fn promotion_boundaries_are_inclusive() {
        let criteria = criteria();
        let mut input = evidence();
        input.residual_surprise = 0.35;
        input.confidence = 0.75;
        let decision =
            promotion_decision(MemoryTier::Medium, "current", "decision", &input, &criteria);
        assert!(decision.promote, "{decision:?}");
        assert!((decision.score - 0.35 - 0.30 - 0.13 - 0.1125).abs() < 1e-12);
    }

    #[test]
    fn non_finite_residual_never_promotes() {
        let criteria = criteria();
        let mut input = evidence();
        input.residual_surprise = f64::NAN;
        assert_eq!(
            promotion_decision(MemoryTier::Medium, "current", "decision", &input, &criteria).gate,
            PromotionGate::ResidualSurprise
        );
        assert_eq!(invar_score(&input), 0.35 + 0.30 + 0.0 + 0.135);
    }

    #[test]
    fn ineligible_rows_never_promote() {
        let criteria = criteria();
        let input = evidence();
        assert_eq!(
            promotion_decision(MemoryTier::Slow, "current", "decision", &input, &criteria).gate,
            PromotionGate::NotMedium
        );
        assert_eq!(
            promotion_decision(
                MemoryTier::Medium,
                "archived",
                "decision",
                &input,
                &criteria
            )
            .gate,
            PromotionGate::NotCurrent
        );
        assert_eq!(
            promotion_decision(MemoryTier::Medium, "current", "fact", &input, &criteria).gate,
            PromotionGate::KindIneligible
        );
        let mut pinned = input;
        pinned.pinned = true;
        assert_eq!(
            promotion_decision(
                MemoryTier::Medium,
                "current",
                "decision",
                &pinned,
                &criteria
            )
            .gate,
            PromotionGate::Pinned
        );
    }
}
