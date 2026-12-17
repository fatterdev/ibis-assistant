//! Tripartite synapse plasticity (WQ-9 `T3.1`).
//!
//! Pure math over [`SynapseState`]; the repository persists the result. The
//! edge lives on `derived_from`/`co_activated` only — never on AST or
//! structural edges.
//!
//! Contract (spec §2.3.5):
//! - `λ_edge = 0.02·(1 − 0.85·a)`, `w ∈ [0.05, 2.0]`;
//! - co-activation: `count += 1`, `a += d_g`, where `d_g = 0.25` on a new
//!   session and `0.05` on the same or a missing session;
//! - slow glial decay: `a *= exp(−0.002·days)`, `a ∈ [0, 1]`.

use chrono::{DateTime, Utc};
use ibis_db::tables::SynapseState;
use ibis_db::value::{Datetime, F64, I64};

use super::SynapseSettings;

/// Base edge decay per day (spec §2.3.5).
pub const EDGE_BASE_DECAY_PER_DAY: f64 = 0.02;
/// Slow glial decay per day.
pub const GLIAL_DECAY_PER_DAY: f64 = 0.002;
/// Glial potentiation on a new session.
pub const GLIAL_LTP_NEW_SESSION: f64 = 0.25;
/// Glial potentiation on the same (or a missing) session.
pub const GLIAL_LTP_SAME_SESSION: f64 = 0.05;
/// Synaptic weight bounds.
pub const SYNAPTIC_WEIGHT_MIN: f64 = 0.05;
pub const SYNAPTIC_WEIGHT_MAX: f64 = 2.0;

pub fn weight_of(state: &SynapseState) -> f64 {
    state
        .synaptic_weight
        .map(|value| value.0)
        .filter(|value| value.is_finite())
        .unwrap_or(1.0)
}

/// Public glial-trace accessor (the T3.5 sweep decays the trace and the
/// weight from separate anchors).
pub fn trace_of(state: &SynapseState) -> f64 {
    glial_of(state)
}

fn glial_of(state: &SynapseState) -> f64 {
    state
        .glial_trace
        .map(|value| value.0)
        .filter(|value| value.is_finite())
        .unwrap_or(0.0)
        .clamp(0.0, 1.0)
}

fn count_of(state: &SynapseState) -> i64 {
    state
        .coactivation_count
        .map(|value| value.0)
        .unwrap_or(1)
        .max(0)
}

/// `d_g` for one co-activation: `0.25` when the session differs from the
/// edge's last session, `0.05` when it is the same or absent.
pub fn glial_delta(previous_session: Option<&str>, session: Option<&str>) -> f64 {
    match (session, previous_session) {
        (Some(current), Some(previous)) if current == previous => GLIAL_LTP_SAME_SESSION,
        (Some(_), _) => GLIAL_LTP_NEW_SESSION,
        (None, _) => GLIAL_LTP_SAME_SESSION,
    }
}

/// The next state after one co-activation. Weight is unchanged here: the
/// glial trace modulates the *decay* of the weight; the count records the
/// activation history.
pub fn coactivated(
    previous: &SynapseState,
    session_key: Option<&str>,
    now: DateTime<Utc>,
) -> SynapseState {
    let delta = glial_delta(previous.last_session_key.as_deref(), session_key);
    SynapseState {
        synaptic_weight: Some(F64(weight_of(previous))),
        glial_trace: Some(F64((glial_of(previous) + delta).clamp(0.0, 1.0))),
        coactivation_count: Some(I64(count_of(previous).saturating_add(1))),
        last_coactivated_at: Some(Datetime::from(now)),
        last_session_key: session_key.map(str::to_string),
    }
}

/// `λ_edge` for a glial trace.
pub fn edge_decay_rate(glial_trace: f64) -> f64 {
    let glial = if glial_trace.is_finite() {
        glial_trace.clamp(0.0, 1.0)
    } else {
        0.0
    };
    EDGE_BASE_DECAY_PER_DAY * (1.0 - 0.85 * glial)
}

/// Decays one edge by `days` (negative/non-finite input is a no-op).
pub fn decayed(previous: &SynapseState, days: f64) -> SynapseState {
    let days = if days.is_finite() { days.max(0.0) } else { 0.0 };
    let weight = weight_of(previous);
    let glial = glial_of(previous);
    let lambda = edge_decay_rate(glial);
    SynapseState {
        synaptic_weight: Some(F64(
            (weight * (-lambda * days).exp()).clamp(SYNAPTIC_WEIGHT_MIN, SYNAPTIC_WEIGHT_MAX)
        )),
        glial_trace: Some(F64(
            (glial * (-GLIAL_DECAY_PER_DAY * days).exp()).clamp(0.0, 1.0)
        )),
        coactivation_count: Some(I64(count_of(previous))),
        last_coactivated_at: previous.last_coactivated_at,
        last_session_key: previous.last_session_key.clone(),
    }
}

/// Decays only the synaptic weight by `days`, using the resolved
/// `memory.dynamics.synapse` bounds. The glial trace is decayed separately by
/// [`decayed_glial_trace`] because the T3.5 sweep uses a different anchor for
/// the two (the trace is already aged by `coactivate`).
pub fn decayed_weight(weight: f64, glial_trace: f64, days: f64, settings: &SynapseSettings) -> f64 {
    let days = if days.is_finite() { days.max(0.0) } else { 0.0 };
    let weight = if weight.is_finite() { weight } else { 1.0 };
    let glial = if glial_trace.is_finite() {
        glial_trace.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let lambda = settings.lambda_base * (1.0 - 0.85 * glial);
    let min = if settings.w_min.is_finite() {
        settings.w_min.max(0.0)
    } else {
        SYNAPTIC_WEIGHT_MIN
    };
    let max = if settings.w_max.is_finite() {
        settings.w_max.max(min)
    } else {
        SYNAPTIC_WEIGHT_MAX
    };
    (weight * (-lambda * days).exp()).clamp(min, max)
}

/// Decays only the glial trace by `days` (slow `lambda_g`).
pub fn decayed_glial_trace(trace: f64, days: f64, lambda_g: f64) -> f64 {
    let days = if days.is_finite() { days.max(0.0) } else { 0.0 };
    let trace = if trace.is_finite() {
        trace.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let lambda = if lambda_g.is_finite() {
        lambda_g.max(0.0)
    } else {
        GLIAL_DECAY_PER_DAY
    };
    (trace * (-lambda * days).exp()).clamp(0.0, 1.0)
}

/// Effective edge strength used by spreading activation (spec §2.3.6):
/// `w·(1 + 0.5·a)`.
pub fn strength(weight: f64, glial_trace: f64) -> f64 {
    let weight = if weight.is_finite() { weight } else { 0.0 };
    let glial = if glial_trace.is_finite() {
        glial_trace.clamp(0.0, 1.0)
    } else {
        0.0
    };
    weight * (1.0 + 0.5 * glial)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn glial_delta_distinguishes_sessions() {
        assert_eq!(glial_delta(Some("s1"), Some("s1")), 0.05);
        assert_eq!(glial_delta(Some("s1"), Some("s2")), 0.25);
        assert_eq!(glial_delta(None, Some("s1")), 0.25);
        assert_eq!(glial_delta(Some("s1"), None), 0.05);
        assert_eq!(glial_delta(None, None), 0.05);
    }

    #[test]
    fn coactivation_increments_count_and_potentiates_glial() {
        let now = Utc::now();
        let first = coactivated(&SynapseState::default(), Some("s1"), now);
        assert_eq!(first.coactivation_count.map(|v| v.0), Some(2));
        assert!((first.glial_trace.map(|v| v.0).unwrap() - 0.25).abs() < 1e-9);
        assert_eq!(first.last_session_key.as_deref(), Some("s1"));

        let second = coactivated(&first, Some("s1"), now + Duration::seconds(1));
        assert_eq!(second.coactivation_count.map(|v| v.0), Some(3));
        assert!((second.glial_trace.map(|v| v.0).unwrap() - 0.30).abs() < 1e-9);

        let third = coactivated(&second, Some("s2"), now + Duration::seconds(2));
        assert!((third.glial_trace.map(|v| v.0).unwrap() - 0.55).abs() < 1e-9);
    }

    #[test]
    fn glial_is_clamped_to_one() {
        let state = SynapseState {
            glial_trace: Some(F64(0.95)),
            ..Default::default()
        };
        let next = coactivated(&state, Some("new"), Utc::now());
        assert_eq!(next.glial_trace.map(|v| v.0), Some(1.0));
    }

    #[test]
    fn decay_respects_weight_bounds() {
        let state = SynapseState {
            synaptic_weight: Some(F64(1.0)),
            ..Default::default()
        };
        let decayed_state = decayed(&state, 10_000.0);
        assert!((decayed_state.synaptic_weight.unwrap().0 - SYNAPTIC_WEIGHT_MIN).abs() < 1e-9);

        let heavy = SynapseState {
            synaptic_weight: Some(F64(5.0)),
            ..Default::default()
        };
        let decayed_heavy = decayed(&heavy, 0.0);
        assert!((decayed_heavy.synaptic_weight.unwrap().0 - SYNAPTIC_WEIGHT_MAX).abs() < 1e-9);
    }

    #[test]
    fn high_glial_slows_edge_decay() {
        let cold = edge_decay_rate(0.0);
        let warm = edge_decay_rate(1.0);
        assert!(warm < cold, "warm={warm} cold={cold}");
        assert!((cold - 0.02).abs() < 1e-9);
        assert!((warm - 0.003).abs() < 1e-9);
    }

    #[test]
    fn glial_decays_slowly() {
        let state = SynapseState {
            glial_trace: Some(F64(1.0)),
            ..Default::default()
        };
        let after = decayed(&state, 1_000.0);
        let expected = (-0.002 * 1_000.0f64).exp();
        assert!((after.glial_trace.unwrap().0 - expected).abs() < 1e-9);
    }

    #[test]
    fn negative_days_are_a_noop() {
        let state = SynapseState {
            synaptic_weight: Some(F64(1.0)),
            glial_trace: Some(F64(0.4)),
            ..Default::default()
        };
        let after = decayed(&state, -10.0);
        assert_eq!(after.synaptic_weight.unwrap().0, 1.0);
        assert_eq!(after.glial_trace.unwrap().0, 0.4);
    }

    #[test]
    fn strength_uses_the_glial_boost() {
        assert!((strength(1.0, 0.0) - 1.0).abs() < 1e-9);
        assert!((strength(1.0, 1.0) - 1.5).abs() < 1e-9);
        assert!((strength(2.0, 0.5) - 2.5).abs() < 1e-9);
    }
}
