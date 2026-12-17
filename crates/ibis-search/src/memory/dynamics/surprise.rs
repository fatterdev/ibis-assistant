//! Surprise signal extraction and the hierarchical cluster key (WQ-9 `T2.1`).
//!
//! This module is the pure, deterministic half of the dynamics pipeline: it
//! turns the artifacts already produced by code ingestion and memory writes
//! into the three surprise components and the cluster identity. It performs no
//! I/O and never touches ranking; `T2.2` adds the fast-weight update and the
//! `T2.4` hook calls these functions.
//!
//! # Structural fingerprint
//!
//! [`StructuralFingerprint`] is built from AST symbols (kind, name, signature
//! hash, body hash, start line), imports and call edges. [`StructuralDiff`]
//! classifies the change set with the spec weights:
//!
//! | change | weight |
//! |---|---|
//! | added / removed symbol | 1.0 |
//! | signature | 0.9 |
//! | body | 0.5 |
//! | import | 0.4 |
//! | call | 0.6 |
//! | format (line movement only) | 0.1 |
//! | file added | 0.8 |
//! | file deleted | 1.0 |
//!
//! `S_struct = clamp(max(weights) + 0.1·(n_changes−1), 0, 1)`.
//!
//! # Cluster key
//!
//! The hierarchy is **workstream → issue → directory → kind**; free tags are
//! never part of the key. The formats are the spec §2.3.1 forms:
//!
//! ```text
//! memory:{project}:{scope}:{workstream|issue|dir}:{kind}
//! file:{project}:{scope}:{dir}:{symbol_or_-}
//! issue:{project}:{scope}:{issue_id}
//! session:{project}:{scope}:{session_key}
//! project:{project}:{scope}
//! ```
//!
//! `scope` is `team` or `personal:<owner>`. A file/symbol event without a
//! directory is **not anchored** and is skipped ([`resolve_cluster_key`]
//! returns `None`).

use std::collections::BTreeSet;

use ibis_db::tables::{StructuralFingerprint, SymbolFingerprint};

use crate::memory::dynamics::momentum::{self, MomentumOutcome};
use crate::memory::dynamics::repo::{ClusterKey, ClusterState};
use crate::memory::dynamics::{
    FastWeightsSettings, MomentumSettings, SurpriseSettings, TopDownSettings,
};

/// Weight of the semantic component in the combined surprise.
pub const SURPRISE_WEIGHT_SEMANTIC: f64 = 0.55;
/// Weight of the structural component in the combined surprise.
pub const SURPRISE_WEIGHT_STRUCTURAL: f64 = 0.30;
/// Weight of the ticket component in the combined surprise.
pub const SURPRISE_WEIGHT_TICKET: f64 = 0.15;

/// Structural change classes and their spec weights.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeClass {
    Added,
    Removed,
    Signature,
    Body,
    Import,
    Call,
    Format,
    FileAdded,
    FileDeleted,
}

impl ChangeClass {
    /// Spec §2.3.3 weight.
    pub fn weight(self) -> f64 {
        match self {
            ChangeClass::Added | ChangeClass::Removed | ChangeClass::FileDeleted => 1.0,
            ChangeClass::Signature => 0.9,
            ChangeClass::FileAdded => 0.8,
            ChangeClass::Call => 0.6,
            ChangeClass::Body => 0.5,
            ChangeClass::Import => 0.4,
            ChangeClass::Format => 0.1,
        }
    }

    /// Stable lowercase name for shadow logs and tests.
    pub fn as_str(self) -> &'static str {
        match self {
            ChangeClass::Added => "added",
            ChangeClass::Removed => "removed",
            ChangeClass::Signature => "signature",
            ChangeClass::Body => "body",
            ChangeClass::Import => "import",
            ChangeClass::Call => "call",
            ChangeClass::Format => "format",
            ChangeClass::FileAdded => "file_added",
            ChangeClass::FileDeleted => "file_deleted",
        }
    }
}

/// One classified structural change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuralChange {
    pub class: ChangeClass,
    /// Symbol name for symbol changes; empty for file/import/call changes.
    pub symbol: String,
    /// Human-readable detail (symbol name, import/call delta, line move).
    pub detail: String,
}

/// The classified diff of two file versions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StructuralDiff {
    pub changes: Vec<StructuralChange>,
}

impl StructuralDiff {
    /// Classifies `old -> new`. `None` means the file is absent on that side.
    /// A non-anchored fingerprint (no symbols/imports/calls) contributes no
    /// signal, so a fallback-only file is skipped rather than reported as a
    /// file add/delete.
    pub fn classify(
        old: Option<&StructuralFingerprint>,
        new: Option<&StructuralFingerprint>,
    ) -> Self {
        let mut changes = Vec::new();
        match (old, new) {
            (None, None) => {}
            (None, Some(new)) => {
                if new.is_anchored() {
                    changes.push(StructuralChange {
                        class: ChangeClass::FileAdded,
                        symbol: String::new(),
                        detail: "file added".to_string(),
                    });
                }
            }
            (Some(old), None) => {
                if old.is_anchored() {
                    changes.push(StructuralChange {
                        class: ChangeClass::FileDeleted,
                        symbol: String::new(),
                        detail: "file deleted".to_string(),
                    });
                }
            }
            (Some(old), Some(new)) => classify_present(old, new, &mut changes),
        }
        StructuralDiff { changes }
    }

    /// `S_struct = clamp(max(weights) + 0.1·(n−1), 0, 1)`; an empty diff is 0.
    pub fn score(&self) -> f64 {
        let Some(max) = self
            .changes
            .iter()
            .map(|change| change.class.weight())
            .fold(None, |max: Option<f64>, weight| {
                Some(max.map_or(weight, |current| current.max(weight)))
            })
        else {
            return 0.0;
        };
        (max + 0.1 * (self.changes.len().saturating_sub(1)) as f64).clamp(0.0, 1.0)
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

fn symbol_map(
    fingerprint: &StructuralFingerprint,
) -> std::collections::BTreeMap<(String, String), &SymbolFingerprint> {
    let mut map = std::collections::BTreeMap::new();
    for symbol in &fingerprint.symbols {
        map.insert((symbol.name.clone(), symbol.kind.clone()), symbol);
    }
    map
}

fn classify_present(
    old: &StructuralFingerprint,
    new: &StructuralFingerprint,
    changes: &mut Vec<StructuralChange>,
) {
    let old_symbols = symbol_map(old);
    let new_symbols = symbol_map(new);

    for ((name, kind), old_symbol) in &old_symbols {
        match new_symbols.get(&(name.clone(), kind.clone())) {
            None => changes.push(StructuralChange {
                class: ChangeClass::Removed,
                symbol: name.clone(),
                detail: format!("removed {name}"),
            }),
            Some(new_symbol) => {
                if old_symbol.signature_hash != new_symbol.signature_hash {
                    changes.push(StructuralChange {
                        class: ChangeClass::Signature,
                        symbol: name.clone(),
                        detail: format!("signature changed for {name}"),
                    });
                } else if old_symbol.body_hash != new_symbol.body_hash {
                    changes.push(StructuralChange {
                        class: ChangeClass::Body,
                        symbol: name.clone(),
                        detail: format!("body changed for {name}"),
                    });
                } else if old_symbol.start_line != new_symbol.start_line {
                    changes.push(StructuralChange {
                        class: ChangeClass::Format,
                        symbol: name.clone(),
                        detail: format!(
                            "line moved for {name}: {} -> {}",
                            old_symbol.start_line, new_symbol.start_line
                        ),
                    });
                }
            }
        }
    }
    for (name, kind) in new_symbols.keys() {
        if !old_symbols.contains_key(&(name.clone(), kind.clone())) {
            changes.push(StructuralChange {
                class: ChangeClass::Added,
                symbol: name.clone(),
                detail: format!("added {name}"),
            });
        }
    }

    let old_imports: BTreeSet<&str> = old.imports.iter().map(String::as_str).collect();
    let new_imports: BTreeSet<&str> = new.imports.iter().map(String::as_str).collect();
    if old_imports != new_imports {
        changes.push(StructuralChange {
            class: ChangeClass::Import,
            symbol: String::new(),
            detail: format!(
                "imports added={:?} removed={:?}",
                new_imports.difference(&old_imports).collect::<Vec<_>>(),
                old_imports.difference(&new_imports).collect::<Vec<_>>()
            ),
        });
    }

    let old_calls: BTreeSet<&str> = old.call_edges.iter().map(String::as_str).collect();
    let new_calls: BTreeSet<&str> = new.call_edges.iter().map(String::as_str).collect();
    if old_calls != new_calls {
        changes.push(StructuralChange {
            class: ChangeClass::Call,
            symbol: String::new(),
            detail: format!(
                "calls added={:?} removed={:?}",
                new_calls.difference(&old_calls).collect::<Vec<_>>(),
                old_calls.difference(&new_calls).collect::<Vec<_>>()
            ),
        });
    }
}

/// The ticket component: a transition weight (state change) and the semantic
/// similarity to the ticket, whichever is larger. Both optional: a memory
/// without a ticket contributes no component.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TicketSignal {
    pub transition_weight: Option<f64>,
    pub semantic: Option<f64>,
}

impl TicketSignal {
    /// `S_ticket = max(transition_weight, S_sem_ticket)` over the present
    /// values; `None` when neither is present.
    pub fn score(&self) -> Option<f64> {
        let transition = sanitize_score(self.transition_weight);
        let semantic = sanitize_score(self.semantic);
        match (transition, semantic) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0.0).max(b.unwrap_or(0.0))),
        }
    }
}

/// The three surprise inputs. Each component is optional; the combined score
/// normalizes by the weights of the **present** components (spec §2.3.3).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SurpriseInput {
    pub semantic: Option<f64>,
    pub structural: Option<f64>,
    pub ticket: Option<f64>,
}

impl SurpriseInput {
    /// Builds the input from an optional semantic score, a classified diff and
    /// an optional ticket signal. A diff with no changes contributes no
    /// structural component (rather than a 0 that would dilute the mix).
    pub fn from_parts(
        semantic: Option<f64>,
        diff: Option<&StructuralDiff>,
        ticket: Option<&TicketSignal>,
    ) -> Self {
        SurpriseInput {
            semantic,
            structural: diff.and_then(|diff| (!diff.is_empty()).then(|| diff.score())),
            ticket: ticket.and_then(TicketSignal::score),
        }
    }

    /// `S = (0.55·S_sem + 0.30·S_struct + 0.15·S_ticket) / present_weight_sum`.
    /// `None` when no component is present. Components are clamped to 0..=1;
    /// NaN/infinite inputs are ignored.
    pub fn combined(&self) -> Option<f64> {
        let components = [
            (SURPRISE_WEIGHT_SEMANTIC, sanitize_score(self.semantic)),
            (SURPRISE_WEIGHT_STRUCTURAL, sanitize_score(self.structural)),
            (SURPRISE_WEIGHT_TICKET, sanitize_score(self.ticket)),
        ];
        let mut weighted = 0.0;
        let mut weights = 0.0;
        for (weight, value) in components {
            if let Some(value) = value {
                weighted += weight * value;
                weights += weight;
            }
        }
        (weights > 0.0).then(|| (weighted / weights).clamp(0.0, 1.0))
    }
}

fn sanitize_score(value: Option<f64>) -> Option<f64> {
    value
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 1.0))
}

// ---------------------------------------------------------------------------
// Fast weights: associative prediction and the Delta Rule (WQ-9 T2.2)
// ---------------------------------------------------------------------------

/// Numerical floor below which a vector is treated as having no direction.
pub const NORM_EPSILON: f64 = 1e-12;

/// One prediction of the cluster's slot state for an event embedding
/// (spec §2.3.2).
#[derive(Debug, Clone, PartialEq)]
pub struct SlotPrediction {
    /// Attention over **all** slots (`0.0` for a slot with weight `<= 0`).
    pub attention: Vec<f64>,
    /// Normalized prediction `ê_t` (empty when the slots have no direction).
    pub prediction: Vec<f64>,
    /// Gradient `g_t = e_t − ê_t` (empty when there is no prediction).
    pub gradient: Vec<f64>,
    /// `S_sem = clamp(1 − <e_t, ê_t>, 0, 1)`; `1.0` when no prediction exists.
    pub semantic_surprise: f64,
    /// Largest cosine similarity to an active slot (`0.0` when none).
    pub max_similarity: f64,
}

impl SlotPrediction {
    /// `true` when the slot state produced a prediction direction.
    pub fn has_prediction(&self) -> bool {
        !self.prediction.is_empty()
    }

    fn empty(semantic_surprise: f64) -> Self {
        SlotPrediction {
            attention: Vec::new(),
            prediction: Vec::new(),
            gradient: Vec::new(),
            semantic_surprise,
            max_similarity: 0.0,
        }
    }
}

/// Normalizes `values` to a unit vector. `None` for an empty/zero/non-finite
/// vector: a directionless embedding is a caller bug, never a zero vector.
///
/// The norm is computed after scaling by the largest magnitude, so a vector of
/// huge or tiny values neither overflows nor underflows.
pub fn normalize_vector(values: &[f64]) -> Option<Vec<f64>> {
    if values.is_empty() || values.iter().any(|value| !value.is_finite()) {
        return None;
    }
    let max = values
        .iter()
        .map(|value| value.abs())
        .fold(0.0_f64, f64::max);
    if max == 0.0 {
        return None;
    }
    let scaled: Vec<f64> = values.iter().map(|value| value / max).collect();
    let norm = scaled.iter().map(|value| value * value).sum::<f64>().sqrt();
    if !norm.is_finite() || norm < NORM_EPSILON {
        return None;
    }
    Some(scaled.iter().map(|value| value / norm).collect())
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Softmax with max-subtraction (spec §2.3.2: numerical stability for the
/// `1/τ_attn` scale). A degenerate row (all `−∞`) falls back to uniform.
pub fn softmax_attention(logits: &[f64]) -> Vec<f64> {
    if logits.is_empty() {
        return Vec::new();
    }
    let max = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut exps: Vec<f64> = logits.iter().map(|logit| (logit - max).exp()).collect();
    let sum: f64 = exps.iter().sum();
    if !sum.is_finite() || sum <= 0.0 {
        return vec![1.0 / logits.len() as f64; logits.len()];
    }
    for exp in &mut exps {
        *exp /= sum;
    }
    exps
}

/// Predicts the event from the slot state: softmax attention over the slots
/// with a positive weight, the normalized weighted sum and the cosine
/// gradient. Slots are normalized defensively, so a legacy row that predates
/// the codec still yields a true cosine.
pub fn predict_slots(
    embedding: &[f64],
    slots: &[Vec<f64>],
    weights: &[f64],
    tau_attn: f64,
) -> crate::Result<SlotPrediction> {
    let event = normalize_vector(embedding).ok_or_else(|| {
        crate::SearchError::other(
            "memory dynamics: embedding has no direction (zero or non-finite)",
        )
    })?;
    if !tau_attn.is_finite() || tau_attn <= 0.0 {
        return Err(crate::SearchError::other(format!(
            "memory dynamics: tau_attn must be positive and finite, got {tau_attn}"
        )));
    }
    if slots.is_empty() {
        return Ok(SlotPrediction::empty(1.0));
    }
    if !weights.is_empty() && weights.len() != slots.len() {
        return Err(crate::SearchError::other(format!(
            "memory dynamics: {} slot weights for {} slots",
            weights.len(),
            slots.len()
        )));
    }

    let mut normalized = Vec::with_capacity(slots.len());
    for (index, slot) in slots.iter().enumerate() {
        let slot = normalize_vector(slot).ok_or_else(|| {
            crate::SearchError::other(format!(
                "memory dynamics: slot {index} has no direction (zero or non-finite)"
            ))
        })?;
        normalized.push(slot);
    }

    let mut attention = vec![0.0; slots.len()];
    let mut active = Vec::new();
    let mut logits = Vec::new();
    for (index, slot) in normalized.iter().enumerate() {
        let weight = weights.get(index).copied().unwrap_or(1.0);
        if !weight.is_finite() {
            return Err(crate::SearchError::other(format!(
                "memory dynamics: slot {index} weight is not finite"
            )));
        }
        if weight > 0.0 {
            logits.push(dot(&event, slot) / tau_attn);
            active.push(index);
        }
    }
    if active.is_empty() {
        return Ok(SlotPrediction::empty(1.0));
    }

    let softmax = softmax_attention(&logits);
    let mut weighted = vec![0.0; event.len()];
    let mut max_similarity = f64::NEG_INFINITY;
    for (position, &index) in active.iter().enumerate() {
        let attention_weight = softmax[position];
        attention[index] = attention_weight;
        for (value, slot_value) in weighted.iter_mut().zip(&normalized[index]) {
            *value += attention_weight * slot_value;
        }
        max_similarity = max_similarity.max(dot(&event, &normalized[index]));
    }
    let max_similarity = max_similarity.max(0.0);

    let Some(prediction) = normalize_vector(&weighted) else {
        // The active slots cancel out: there is no direction to be surprised by.
        return Ok(SlotPrediction {
            attention,
            max_similarity,
            ..SlotPrediction::empty(1.0)
        });
    };
    let gradient = event
        .iter()
        .zip(&prediction)
        .map(|(event_value, predicted)| event_value - predicted)
        .collect();
    let semantic_surprise = (1.0 - dot(&event, &prediction)).clamp(0.0, 1.0);
    Ok(SlotPrediction {
        attention,
        prediction,
        gradient,
        semantic_surprise,
        max_similarity,
    })
}

/// Result of one slot update.
#[derive(Debug, Clone, PartialEq)]
pub struct SlotUpdate {
    pub prediction: SlotPrediction,
    /// `true` when the event allocated a new slot (no Delta Rule ran).
    pub allocated: bool,
    /// `true` for the first event of an empty cluster (seed, no gate).
    pub seeded: bool,
    /// WQ-9 T3.3: the slot the event attended (allocated or updated); the
    /// repository writes only this `memory_cluster_slot` row.
    pub attended_slot: Option<usize>,
}

/// Applies one event to the slot state (spec §2.3.2):
///
/// - empty cluster → direct allocation `s_0 = e_t`, weight `1.0`;
/// - `slot_count < K` and `max <e_t,s_i> < alloc_threshold` → new slot `e_t`;
/// - otherwise the attention-modulated Delta Rule, with the optional momentum
///   vector `M_t` (T2.3 supplies it; an empty/`None` momentum is a no-op).
///
/// Slots are normalized in place; weights follow
/// `γ·w_i + (1−γ)·a_i` and are clamped to `0..=1`.
pub fn update_slots(
    slots: &mut Vec<Vec<f64>>,
    weights: &mut Vec<f64>,
    embedding: &[f64],
    fast: &FastWeightsSettings,
    momentum: Option<&[f64]>,
) -> crate::Result<SlotUpdate> {
    let event = normalize_vector(embedding).ok_or_else(|| {
        crate::SearchError::other(
            "memory dynamics: embedding has no direction (zero or non-finite)",
        )
    })?;
    if slots.is_empty() {
        slots.push(event);
        weights.clear();
        weights.push(1.0);
        return Ok(SlotUpdate {
            prediction: SlotPrediction::empty(0.0),
            allocated: true,
            seeded: true,
            attended_slot: Some(0),
        });
    }

    for (index, slot) in slots.iter_mut().enumerate() {
        *slot = normalize_vector(slot).ok_or_else(|| {
            crate::SearchError::other(format!(
                "memory dynamics: slot {index} has no direction (zero or non-finite)"
            ))
        })?;
    }
    if weights.is_empty() {
        *weights = vec![1.0; slots.len()];
    }
    if weights.len() != slots.len() {
        return Err(crate::SearchError::other(format!(
            "memory dynamics: {} slot weights for {} slots",
            weights.len(),
            slots.len()
        )));
    }

    let prediction = predict_slots(&event, slots, weights, fast.tau_attn)?;
    if slots.len() < fast.slots && prediction.max_similarity < fast.alloc_threshold {
        slots.push(event);
        weights.push(1.0);
        return Ok(SlotUpdate {
            prediction,
            allocated: true,
            seeded: false,
            attended_slot: Some(slots.len() - 1),
        });
    }

    let momentum = match momentum {
        Some(values) if !values.is_empty() => {
            if values.len() != event.len() {
                return Err(crate::SearchError::other(format!(
                    "memory dynamics: momentum has {} values, expected {}",
                    values.len(),
                    event.len()
                )));
            }
            Some(normalize_vector(values).ok_or_else(|| {
                crate::SearchError::other(
                    "memory dynamics: momentum has no direction (zero or non-finite)",
                )
            })?)
        }
        _ => None,
    };

    for (index, slot) in slots.iter_mut().enumerate() {
        let attention = prediction.attention[index];
        let mut next = Vec::with_capacity(slot.len());
        for (position, slot_value) in slot.iter().enumerate() {
            let delta = fast.eta_slot * attention * (event[position] - slot_value);
            let momentum_term = momentum.as_ref().map_or(0.0, |momentum| {
                fast.mu_slot * attention * momentum[position]
            });
            next.push(slot_value + delta + momentum_term);
        }
        if let Some(normalized) = normalize_vector(&next) {
            *slot = normalized;
        }
        weights[index] = (fast.gamma_slot * weights[index] + (1.0 - fast.gamma_slot) * attention)
            .clamp(0.0, 1.0);
    }

    let attended_slot = prediction
        .attention
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(index, _)| index);
    Ok(SlotUpdate {
        prediction,
        allocated: false,
        seeded: false,
        attended_slot,
    })
}

/// One Welford step of the surprise gate (spec §2.3.3).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WelfordUpdate {
    /// Events after the first one (the first event is the seed, count 0).
    pub count: i64,
    pub mean: f64,
    pub m2: f64,
    pub std_dev: f64,
    /// `cold_start_threshold` until `count >= min_members`, then
    /// `clamp(mean + θ_k·std, θ_min, θ_max)`.
    pub threshold: f64,
}

/// Folds one combined surprise into the running mean/variance. The first
/// event of a cluster never reaches this function (`member_count` stays 0 and
/// no Welford state is written).
pub fn update_welford(
    mean: f64,
    m2: f64,
    count: i64,
    value: f64,
    settings: &SurpriseSettings,
) -> WelfordUpdate {
    let mean = if mean.is_finite() { mean } else { 0.0 };
    let m2 = if m2.is_finite() { m2 } else { 0.0 };
    let value = value.clamp(0.0, 1.0);
    let n = count.max(0) + 1;
    let delta = value - mean;
    let new_mean = mean + delta / n as f64;
    let new_m2 = m2 + delta * (value - new_mean);
    let std_dev = if n > 1 {
        (new_m2.max(0.0) / (n - 1) as f64).sqrt()
    } else {
        0.0
    };
    let threshold = if (n as usize) >= settings.min_members_for_dynamic_threshold {
        (new_mean + settings.theta_k * std_dev).clamp(settings.theta_min, settings.theta_max)
    } else {
        settings.cold_start_threshold
    };
    WelfordUpdate {
        count: n,
        mean: new_mean,
        m2: new_m2,
        std_dev,
        threshold,
    }
}

/// Result of one [`update_fast_weights`] call: the signal plus the gate.
#[derive(Debug, Clone, PartialEq)]
pub struct FastWeightsOutcome {
    pub semantic_surprise: f64,
    /// Combined surprise (semantic + present structural/ticket components);
    /// `None` only for the first event, which is a seed, not a surprise.
    pub combined_surprise: Option<f64>,
    pub attention: Vec<f64>,
    pub gradient: Vec<f64>,
    pub allocated_slot: bool,
    /// WQ-9 T3.3: the attended slot index (allocated or Delta-Rule updated).
    pub attended_slot: Option<usize>,
    /// `true` for the first event of an empty cluster.
    pub seeded: bool,
    pub slot_count: usize,
    /// `None` for the first event (no gate); then the Welford threshold.
    pub threshold: Option<f64>,
    /// `true` = the event may be captured (`S >= θ`, or a `user` source).
    pub capture: bool,
    pub member_count: i64,
    pub welford_mean: f64,
    pub welford_m2: f64,
}

/// Result of one [`update_fast_weights_with_momentum`] call: the T2.2 signal
/// plus the T2.3 momentum step.
#[derive(Debug, Clone, PartialEq)]
pub struct FastWeightsMomentumOutcome {
    pub fast: FastWeightsOutcome,
    /// `None` on the seed event (no prediction, no momentum step).
    pub momentum: Option<MomentumOutcome>,
}

/// How the core obtains the momentum vector handed to the Delta Rule.
enum MomentumPlan<'a> {
    /// T2.2 API: the caller supplies the momentum (or `None`).
    External(Option<&'a [f32]>),
    /// T2.3 API: the integrator computes it from the prediction gradient.
    Integrated {
        conflict_score: f64,
        elapsed_secs: f64,
        settings: &'a MomentumSettings,
        top_down: &'a TopDownSettings,
    },
}

/// Applies one event to a persisted cluster state and returns the surprise
/// gate. This is the T2.4 ingest hook's pure core: it never touches the
/// database, so the caller batches the write through the T1.3 repository.
///
/// `structural` is [`StructuralDiff::score`] (already present-only) and
/// `ticket` is the optional [`TicketSignal`]; both are folded with the
/// semantic component by the spec weights. `momentum` is the T2.2 external
/// hook (T2.3 computes it; an empty/`None` momentum is a no-op).
#[allow(clippy::too_many_arguments)]
pub fn update_fast_weights(
    state: &mut ClusterState,
    embedding: &[f32],
    structural: Option<f64>,
    ticket: Option<&TicketSignal>,
    fast: &FastWeightsSettings,
    surprise: &SurpriseSettings,
    momentum: Option<&[f32]>,
    bypass_gate: bool,
) -> crate::Result<FastWeightsOutcome> {
    Ok(update_fast_weights_core(
        state,
        embedding,
        structural,
        ticket,
        fast,
        surprise,
        MomentumPlan::External(momentum),
        bypass_gate,
    )?
    .0)
}

/// Applies one event and the T2.3 momentum step (§2.3.4/§2.3.7).
///
/// The integrator is updated from the **pre-update** prediction gradient, so
/// the Delta Rule of this same event already benefits from `M_t`.
/// `conflict_score` is the top-down score (0 when no invariant applies) and
/// `elapsed_secs` the gap since the cluster's previous event (0 for the first
/// event after a seed).
#[allow(clippy::too_many_arguments)]
pub fn update_fast_weights_with_momentum(
    state: &mut ClusterState,
    embedding: &[f32],
    structural: Option<f64>,
    ticket: Option<&TicketSignal>,
    conflict_score: f64,
    elapsed_secs: f64,
    fast: &FastWeightsSettings,
    surprise: &SurpriseSettings,
    momentum_settings: &MomentumSettings,
    top_down: &TopDownSettings,
    bypass_gate: bool,
) -> crate::Result<FastWeightsMomentumOutcome> {
    let (fast, momentum) = update_fast_weights_core(
        state,
        embedding,
        structural,
        ticket,
        fast,
        surprise,
        MomentumPlan::Integrated {
            conflict_score,
            elapsed_secs,
            settings: momentum_settings,
            top_down,
        },
        bypass_gate,
    )?;
    Ok(FastWeightsMomentumOutcome { fast, momentum })
}

#[allow(clippy::too_many_arguments)]
fn update_fast_weights_core(
    state: &mut ClusterState,
    embedding: &[f32],
    structural: Option<f64>,
    ticket: Option<&TicketSignal>,
    fast: &FastWeightsSettings,
    surprise: &SurpriseSettings,
    plan: MomentumPlan<'_>,
    bypass_gate: bool,
) -> crate::Result<(FastWeightsOutcome, Option<MomentumOutcome>)> {
    let embedding: Vec<f64> = embedding.iter().map(|value| f64::from(*value)).collect();
    let event = normalize_vector(&embedding).ok_or_else(|| {
        crate::SearchError::other(
            "memory dynamics: embedding has no direction (zero or non-finite)",
        )
    })?;

    if state.slots.is_empty() {
        state
            .slots
            .push(event.iter().map(|value| *value as f32).collect());
        state.slot_weights.clear();
        state.slot_weights.push(1.0);
        return Ok((
            FastWeightsOutcome {
                semantic_surprise: 0.0,
                combined_surprise: None,
                attention: Vec::new(),
                gradient: Vec::new(),
                allocated_slot: true,
                attended_slot: Some(0),
                seeded: true,
                slot_count: state.slots.len(),
                threshold: None,
                capture: true,
                member_count: state.member_count,
                welford_mean: state.surprise_mean,
                welford_m2: state.surprise_m2,
            },
            None,
        ));
    }

    // Work on f64 copies, exactly like `update_slots`; the f32 row is written
    // back only after the whole step succeeded (a failed cast never leaves a
    // half-updated state behind).
    let mut slots: Vec<Vec<f64>> = state
        .slots
        .iter()
        .map(|slot| slot.iter().map(|value| f64::from(*value)).collect())
        .collect();
    let mut weights: Vec<f64> = state
        .slot_weights
        .iter()
        .map(|weight| f64::from(*weight))
        .collect();

    // Normalize the persisted slots in place, exactly like `update_slots`.
    for (index, slot) in slots.iter_mut().enumerate() {
        *slot = normalize_vector(slot).ok_or_else(|| {
            crate::SearchError::other(format!(
                "memory dynamics: slot {index} has no direction (zero or non-finite)"
            ))
        })?;
    }
    if weights.is_empty() {
        weights = vec![1.0; slots.len()];
    }
    if weights.len() != slots.len() {
        return Err(crate::SearchError::other(format!(
            "memory dynamics: {} slot weights for {} slots",
            weights.len(),
            slots.len()
        )));
    }

    // The gradient of this event is measured against the state *before* the
    // update; `update_slots` recomputes the same deterministic prediction.
    let prediction = predict_slots(&event, &slots, &weights, fast.tau_attn)?;
    let combined = SurpriseInput {
        semantic: Some(prediction.semantic_surprise),
        structural,
        ticket: ticket.and_then(TicketSignal::score),
    }
    .combined()
    .unwrap_or(prediction.semantic_surprise);
    let welford = update_welford(
        state.surprise_mean,
        state.surprise_m2,
        state.member_count,
        combined,
        surprise,
    );

    let (external_momentum, momentum_outcome): (Option<Vec<f64>>, Option<MomentumOutcome>) =
        match plan {
            MomentumPlan::External(values) => (
                values
                    .filter(|values| !values.is_empty())
                    .map(|values| values.iter().map(|value| f64::from(*value)).collect()),
                None,
            ),
            MomentumPlan::Integrated {
                conflict_score,
                elapsed_secs,
                settings,
                top_down,
            } => {
                let outcome = momentum::update_momentum(
                    state,
                    &prediction.gradient,
                    combined,
                    conflict_score,
                    elapsed_secs,
                    welford.threshold,
                    settings,
                    top_down,
                )?;
                let values = outcome
                    .momentum_vec
                    .iter()
                    .map(|value| f64::from(*value))
                    .collect();
                (Some(values), Some(outcome))
            }
        };
    let momentum_values = external_momentum.as_deref();

    let update = update_slots(&mut slots, &mut weights, &event, fast, momentum_values)?;

    // Write back through the f32 row representation; a value that does not
    // survive the cast is a corrupt state, never silently clamped.
    let mut encoded = Vec::with_capacity(slots.len());
    for (index, slot) in slots.iter().enumerate() {
        let mut encoded_slot = Vec::with_capacity(slot.len());
        for value in slot {
            let value = *value as f32;
            if !value.is_finite() {
                return Err(crate::SearchError::other(format!(
                    "memory dynamics: slot {index} overflowed f32"
                )));
            }
            encoded_slot.push(value);
        }
        encoded.push(encoded_slot);
    }
    state.slots = encoded;
    state.slot_weights = weights.iter().map(|weight| *weight as f32).collect();

    state.member_count = welford.count;
    state.surprise_mean = welford.mean;
    state.surprise_m2 = welford.m2;
    let capture = bypass_gate || combined >= welford.threshold;

    Ok((
        FastWeightsOutcome {
            semantic_surprise: prediction.semantic_surprise,
            combined_surprise: Some(combined),
            attention: prediction.attention,
            gradient: prediction.gradient,
            allocated_slot: update.allocated,
            attended_slot: update.attended_slot,
            seeded: false,
            slot_count: state.slots.len(),
            threshold: Some(welford.threshold),
            capture,
            member_count: welford.count,
            welford_mean: welford.mean,
            welford_m2: welford.m2,
        },
        momentum_outcome,
    ))
}

/// What kind of event is being anchored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterEvent {
    Memory,
    File,
    Symbol,
    Issue,
    Session,
    Project,
}

/// The context a caller already knows about an event. Fields that do not
/// apply are `None`; free-form tags are deliberately **not** part of this
/// struct.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterHints {
    pub project: String,
    /// `team` | `personal` (empty = team, the memory default).
    pub visibility: String,
    pub owner: String,
    pub workstream: Option<String>,
    pub issue: Option<String>,
    pub path: Option<String>,
    pub kind: String,
    pub symbol: Option<String>,
    pub session_key: Option<String>,
}

/// Resolves the hierarchical cluster key. Returns `None` when the event is not
/// anchored (missing project/scope, a file/symbol without a directory, an
/// issue/session event without its id).
pub fn resolve_cluster_key(event: ClusterEvent, hints: &ClusterHints) -> Option<ClusterKey> {
    let project = sanitize_key_part(&hints.project);
    if project.is_empty() {
        return None;
    }
    // WQ-13 B6: the readable key part is the label; the assigned repo id is
    // carried separately and never re-derived from the part.
    let repo_id = ibis_db::ids::canonical_repo_ref(&hints.project).unwrap_or_default();
    let scope = cluster_scope(&hints.visibility, &hints.owner)?;

    match event {
        ClusterEvent::Memory => {
            let kind = sanitize_key_part(&hints.kind);
            let kind = if kind.is_empty() {
                "fact".to_string()
            } else {
                kind
            };
            let anchor = hints
                .workstream
                .as_deref()
                .map(sanitize_key_part)
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    hints
                        .issue
                        .as_deref()
                        .map(issue_key)
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| hints.path.as_deref().and_then(directory_key))
                .unwrap_or_else(|| kind.clone());
            Some(
                ClusterKey::new(
                    project.clone(),
                    scope.clone(),
                    "memory",
                    format!("memory:{project}:{scope}:{anchor}:{kind}"),
                )
                .with_repo_id(repo_id.clone()),
            )
        }
        ClusterEvent::File | ClusterEvent::Symbol => {
            let directory = hints.path.as_deref().and_then(directory_key)?;
            let symbol = hints
                .symbol
                .as_deref()
                .map(sanitize_key_part)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "-".to_string());
            let anchor_kind = if event == ClusterEvent::File {
                "file"
            } else {
                "symbol"
            };
            Some(
                ClusterKey::new(
                    project.clone(),
                    scope.clone(),
                    anchor_kind,
                    format!("file:{project}:{scope}:{directory}:{symbol}"),
                )
                .with_repo_id(repo_id.clone()),
            )
        }
        ClusterEvent::Issue => {
            let issue = hints.issue.as_deref().map(issue_key)?;
            if issue.is_empty() {
                return None;
            }
            Some(
                ClusterKey::new(
                    project.clone(),
                    scope.clone(),
                    "issue",
                    format!("issue:{project}:{scope}:{issue}"),
                )
                .with_repo_id(repo_id.clone()),
            )
        }
        ClusterEvent::Session => {
            let session = hints
                .session_key
                .as_deref()
                .map(sanitize_key_part)
                .filter(|value| !value.is_empty())?;
            Some(
                ClusterKey::new(
                    project.clone(),
                    scope.clone(),
                    "session_key",
                    format!("session:{project}:{scope}:{session}"),
                )
                .with_repo_id(repo_id.clone()),
            )
        }
        ClusterEvent::Project => Some(
            ClusterKey::new(
                project.clone(),
                scope.clone(),
                "project",
                format!("project:{project}:{scope}"),
            )
            .with_repo_id(repo_id),
        ),
    }
}

/// `team` or `personal:<owner>`; a personal event without an owner is not
/// anchored. Unknown visibility values fail closed.
pub fn cluster_scope(visibility: &str, owner: &str) -> Option<String> {
    match visibility.trim().to_lowercase().as_str() {
        "" | "team" => Some("team".to_string()),
        "personal" => {
            let owner = sanitize_key_part(owner);
            (!owner.is_empty()).then(|| format!("personal:{owner}"))
        }
        _ => None,
    }
}

/// First directory component of a path (`crates/ibis-db/src/lib.rs` ->
/// `crates`). A bare filename has no directory and is not anchored. Windows
/// separators and a drive prefix are normalized away.
pub fn directory_key(path: &str) -> Option<String> {
    let normalized = path.trim().replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let first = parts.first()?;
    // A single-component path is a bare filename, not a directory.
    if parts.len() < 2 {
        return None;
    }
    let directory = if first.len() == 2 && first.ends_with(':') {
        parts.get(1)?
    } else {
        first
    };
    let directory = sanitize_key_part(directory);
    (!directory.is_empty()).then_some(directory)
}

/// `issue:gh_42` / `issue:⟨gh_42⟩` / `gh_42` -> `gh_42`.
pub fn issue_key(value: &str) -> String {
    let value = value.trim();
    let value = value
        .strip_prefix("issue:")
        .unwrap_or(value)
        .trim_matches(|c| matches!(c, '?' | '⟨' | '⟩' | '`'));
    sanitize_key_part(value)
}

/// Keeps the readable key stable: control characters, `:` and `|` become `_`,
/// whitespace collapses to one `_`. The key is hashed for the record id, so
/// this is presentation only (no SurrealQL injection surface).
pub fn sanitize_key_part(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.trim().chars() {
        if ch.is_control() || ch.is_whitespace() || matches!(ch, ':' | '|' | '\n' | '\r') {
            if !out.ends_with('_') {
                out.push('_');
            }
        } else {
            out.push(ch);
        }
    }
    out.trim_matches('_').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symbol(name: &str, kind: &str, signature: &str, body: &str, line: u32) -> SymbolFingerprint {
        SymbolFingerprint {
            kind: kind.to_string(),
            name: name.to_string(),
            signature_hash: signature.to_string(),
            body_hash: body.to_string(),
            start_line: line,
        }
    }

    fn fingerprint(
        symbols: Vec<SymbolFingerprint>,
        imports: &[&str],
        calls: &[&str],
    ) -> StructuralFingerprint {
        StructuralFingerprint {
            symbols,
            imports: imports.iter().map(|value| value.to_string()).collect(),
            call_edges: calls.iter().map(|value| value.to_string()).collect(),
        }
    }

    fn hints() -> ClusterHints {
        ClusterHints {
            project: "ibis".to_string(),
            visibility: "team".to_string(),
            owner: String::new(),
            workstream: None,
            issue: None,
            path: Some("crates/ibis-search/src/lib.rs".to_string()),
            kind: "decision".to_string(),
            symbol: None,
            session_key: None,
        }
    }

    #[test]
    fn hierarchical_key_prefers_workstream_over_issue_dir_kind() {
        let mut hints = hints();
        hints.workstream = Some("auth refactor".to_string());
        hints.issue = Some("issue:gh_42".to_string());
        let key = resolve_cluster_key(ClusterEvent::Memory, &hints).expect("key");
        assert_eq!(key.anchor_kind, "memory");
        assert_eq!(key.scope, "team");
        assert_eq!(key.anchor_key, "memory:ibis:team:auth_refactor:decision");
        assert_eq!(
            key.record_id(),
            crate::memory::dynamics::repo::cluster_record_id(&key.anchor_key)
        );
    }

    #[test]
    fn issue_beats_dir_and_kind() {
        let mut hints = hints();
        hints.issue = Some("issue:gh_42".to_string());
        let key = resolve_cluster_key(ClusterEvent::Memory, &hints).expect("key");
        assert_eq!(key.anchor_key, "memory:ibis:team:gh_42:decision");
    }

    #[test]
    fn dir_beats_kind() {
        let hints = hints();
        let key = resolve_cluster_key(ClusterEvent::Memory, &hints).expect("key");
        assert_eq!(key.anchor_key, "memory:ibis:team:crates:decision");
    }

    #[test]
    fn kind_is_the_last_resort() {
        let mut hints = hints();
        hints.path = None;
        let key = resolve_cluster_key(ClusterEvent::Memory, &hints).expect("key");
        assert_eq!(key.anchor_key, "memory:ibis:team:decision:decision");
    }

    #[test]
    fn file_and_symbol_need_a_directory() {
        let mut hints = hints();
        hints.path = Some("README.md".to_string());
        assert!(resolve_cluster_key(ClusterEvent::File, &hints).is_none());
        assert!(resolve_cluster_key(ClusterEvent::Symbol, &hints).is_none());

        hints.path = Some("src/README.md".to_string());
        let file = resolve_cluster_key(ClusterEvent::File, &hints).expect("file");
        assert_eq!(file.anchor_kind, "file");
        assert_eq!(file.anchor_key, "file:ibis:team:src:-");
        hints.symbol = Some("run".to_string());
        let symbol = resolve_cluster_key(ClusterEvent::Symbol, &hints).expect("symbol");
        assert_eq!(symbol.anchor_kind, "symbol");
        assert_eq!(symbol.anchor_key, "file:ibis:team:src:run");
    }

    #[test]
    fn personal_scope_requires_an_owner() {
        let mut hints = hints();
        hints.visibility = "personal".to_string();
        assert!(resolve_cluster_key(ClusterEvent::Memory, &hints).is_none());
        hints.owner = "fabio".to_string();
        let key = resolve_cluster_key(ClusterEvent::Memory, &hints).expect("key");
        assert_eq!(key.scope, "personal:fabio");
        assert!(key.anchor_key.starts_with("memory:ibis:personal:fabio:"));
    }

    #[test]
    fn issue_session_and_project_formats() {
        let mut hints = hints();
        hints.issue = Some("issue:gh_42".to_string());
        let issue = resolve_cluster_key(ClusterEvent::Issue, &hints).expect("issue");
        assert_eq!(issue.anchor_kind, "issue");
        assert_eq!(issue.anchor_key, "issue:ibis:team:gh_42");

        hints.session_key = Some("sess 1".to_string());
        let session = resolve_cluster_key(ClusterEvent::Session, &hints).expect("session");
        assert_eq!(session.anchor_kind, "session_key");
        assert_eq!(session.anchor_key, "session:ibis:team:sess_1");

        let project = resolve_cluster_key(ClusterEvent::Project, &hints).expect("project");
        assert_eq!(project.anchor_kind, "project");
        assert_eq!(project.anchor_key, "project:ibis:team");
    }

    #[test]
    fn windows_paths_and_drive_prefixes_normalize() {
        assert_eq!(
            directory_key("crates\\ibis-db\\src\\lib.rs"),
            Some("crates".into())
        );
        assert_eq!(directory_key("C:/repo/src/lib.rs"), Some("repo".into()));
        assert_eq!(directory_key("lib.rs"), None);
    }

    #[test]
    fn structural_diff_classifies_added_removed_signature_body_import_call_format() {
        let old = fingerprint(
            vec![
                symbol("keep", "fn", "sig-a", "body-a", 10),
                symbol("body", "fn", "sig-b", "body-b", 20),
                symbol("sig", "fn", "sig-c", "body-c", 30),
                symbol("gone", "fn", "sig-d", "body-d", 40),
                symbol("moved", "fn", "sig-e", "body-e", 50),
            ],
            &["use a"],
            &["a->b"],
        );
        let new = fingerprint(
            vec![
                symbol("keep", "fn", "sig-a", "body-a", 10),
                symbol("body", "fn", "sig-b", "body-b2", 20),
                symbol("sig", "fn", "sig-c2", "body-c", 30),
                symbol("moved", "fn", "sig-e", "body-e", 55),
                symbol("new", "fn", "sig-f", "body-f", 60),
            ],
            &["use b"],
            &["a->c"],
        );
        let diff = StructuralDiff::classify(Some(&old), Some(&new));
        let classes: BTreeSet<&str> = diff
            .changes
            .iter()
            .map(|change| change.class.as_str())
            .collect();
        for expected in [
            "added",
            "removed",
            "signature",
            "body",
            "import",
            "call",
            "format",
        ] {
            assert!(
                classes.contains(expected),
                "missing {expected}: {classes:?}"
            );
        }
        // max = 1.0, 7 changes -> 1.0 + 0.6 clamps to 1.0.
        assert_eq!(diff.score(), 1.0);
    }

    #[test]
    fn structural_score_uses_max_plus_one_tenth_per_extra_change() {
        let old = fingerprint(vec![symbol("a", "fn", "s", "b", 1)], &[], &[]);
        let new = fingerprint(
            vec![
                symbol("a", "fn", "s", "b2", 1),
                symbol("b", "fn", "s", "b", 2),
            ],
            &[],
            &[],
        );
        let diff = StructuralDiff::classify(Some(&old), Some(&new));
        // added (1.0) + body (0.5) = max 1.0 + 0.1 = 1.0 (clamped).
        assert_eq!(diff.score(), 1.0);

        let only_body = StructuralDiff::classify(
            Some(&old),
            Some(&fingerprint(
                vec![symbol("a", "fn", "s", "b2", 1)],
                &[],
                &[],
            )),
        );
        assert_eq!(only_body.score(), 0.5);
    }

    #[test]
    fn file_added_and_deleted_weights() {
        let file = fingerprint(vec![symbol("a", "fn", "s", "b", 1)], &[], &[]);
        assert_eq!(
            StructuralDiff::classify(None, Some(&file)).score(),
            ChangeClass::FileAdded.weight()
        );
        assert_eq!(
            StructuralDiff::classify(Some(&file), None).score(),
            ChangeClass::FileDeleted.weight()
        );
        let empty = StructuralFingerprint::default();
        assert!(StructuralDiff::classify(None, Some(&empty)).is_empty());
        assert!(StructuralDiff::classify(Some(&empty), None).is_empty());
    }

    #[test]
    fn ticket_signal_takes_the_max_of_present_values() {
        assert_eq!(TicketSignal::default().score(), None);
        assert_eq!(
            TicketSignal {
                transition_weight: Some(0.7),
                semantic: Some(0.4)
            }
            .score(),
            Some(0.7)
        );
        assert_eq!(
            TicketSignal {
                transition_weight: None,
                semantic: Some(0.4)
            }
            .score(),
            Some(0.4)
        );
    }

    #[test]
    fn combined_normalizes_by_present_weights() {
        let all = SurpriseInput {
            semantic: Some(1.0),
            structural: Some(0.5),
            ticket: Some(0.0),
        };
        let expected = (0.55 * 1.0 + 0.30 * 0.5 + 0.15 * 0.0) / (0.55 + 0.30 + 0.15);
        assert!((all.combined().unwrap() - expected).abs() < 1e-12);

        let only_semantic = SurpriseInput {
            semantic: Some(0.8),
            ..Default::default()
        };
        assert_eq!(only_semantic.combined(), Some(0.8));

        let none = SurpriseInput::default();
        assert_eq!(none.combined(), None);
    }

    #[test]
    fn nan_and_out_of_range_are_ignored() {
        assert_eq!(sanitize_score(Some(f64::NAN)), None);
        assert_eq!(sanitize_score(Some(f64::INFINITY)), None);
        assert_eq!(sanitize_score(Some(-1.0)), Some(0.0));
        assert_eq!(sanitize_score(Some(2.0)), Some(1.0));
        let input = SurpriseInput {
            semantic: Some(f64::NAN),
            structural: Some(0.4),
            ticket: None,
        };
        assert_eq!(input.combined(), Some(0.4));
    }

    #[test]
    fn empty_diff_scores_zero_and_from_parts_skips_it() {
        let empty = StructuralDiff::default();
        assert_eq!(empty.score(), 0.0);
        let input = SurpriseInput::from_parts(Some(0.5), Some(&empty), None);
        assert_eq!(input.structural, None);
        assert_eq!(input.combined(), Some(0.5));
    }

    // -----------------------------------------------------------------------
    // WQ-9 T2.2 — fast weights + surprise
    // -----------------------------------------------------------------------

    fn dynamics_settings() -> crate::memory::dynamics::DynamicsSettings {
        crate::memory::dynamics::DynamicsSettings::default()
    }

    fn test_cluster() -> ClusterState {
        let key = ClusterKey::new("ibis", "team", "memory", "memory:ibis:team:crates:decision");
        ClusterState::new(&key.record_id(), &key)
    }

    fn as_f32(values: &[f64]) -> Vec<f32> {
        values.iter().map(|value| *value as f32).collect()
    }

    fn cos_f32(a: &[f32], b: &[f32]) -> f64 {
        let a: Vec<f64> = a.iter().map(|value| f64::from(*value)).collect();
        let b: Vec<f64> = b.iter().map(|value| f64::from(*value)).collect();
        dot(&a, &b)
    }

    #[test]
    fn golden_prediction_and_delta_rule() {
        let settings = dynamics_settings();
        let embedding = vec![2.0, 1.0, 0.0];
        let slots = vec![vec![1.0, 0.0, 0.0], vec![0.0, 1.0, 0.0]];
        let weights = vec![1.0, 1.0];

        let prediction = predict_slots(&embedding, &slots, &weights, 0.15).expect("prediction");
        assert!((prediction.attention[0] - 0.951_727_833_356_587_2).abs() < 1e-9);
        assert!((prediction.attention[1] - 0.048_272_166_643_412_74).abs() < 1e-9);
        assert!((prediction.prediction[0] - 0.998_716_188_999_643_8).abs() < 1e-9);
        assert!((prediction.prediction[1] - 0.050_655_442_254_783_585).abs() < 1e-9);
        assert!((prediction.semantic_surprise - 0.084_067_282_004_505_3).abs() < 1e-9);
        assert!((prediction.gradient[0] - (-0.104_288_998_999_728)).abs() < 1e-9);
        assert!((prediction.gradient[1] - 0.396_558_153_245_174).abs() < 1e-9);

        let mut slots = slots;
        let mut weights = weights;
        let update = update_slots(
            &mut slots,
            &mut weights,
            &embedding,
            &settings.fast_weights,
            None,
        )
        .expect("delta rule");
        assert!(!update.allocated && !update.seeded);
        assert!((slots[0][0] - 0.999_077_013_454_538_7).abs() < 1e-9);
        assert!((slots[0][1] - 0.042_954_873_841_738_066).abs() < 1e-9);
        assert!((slots[1][0] - 0.004_329_105_252_832_218).abs() < 1e-9);
        assert!((slots[1][1] - 0.999_990_629_379_950_5).abs() < 1e-9);
        assert!((weights[0] - 0.995_172_783_335_658_7).abs() < 1e-9);
        assert!((weights[1] - 0.904_827_216_664_341_3).abs() < 1e-9);
    }

    #[test]
    fn softmax_attention_subtracts_the_max() {
        let equal = softmax_attention(&[1000.0, 1000.0]);
        assert!((equal[0] - 0.5).abs() < 1e-12);
        assert!((equal[1] - 0.5).abs() < 1e-12);

        let skewed = softmax_attention(&[0.0, 1.0]);
        let expected = 1.0 / (1.0 + std::f64::consts::E);
        assert!((skewed[0] - expected).abs() < 1e-12);
        assert!((skewed[1] - (1.0 - expected)).abs() < 1e-12);

        // Both logits far below zero: max-subtraction keeps the row finite.
        let negative = softmax_attention(&[-1.0e300, -1.0e300]);
        assert_eq!(negative, vec![0.5, 0.5]);
        assert!(softmax_attention(&[]).is_empty());
    }

    #[test]
    fn first_event_seeds_without_a_gate() {
        let settings = dynamics_settings();
        let mut state = test_cluster();
        let outcome = update_fast_weights(
            &mut state,
            &as_f32(&[1.0, 0.0, 0.0]),
            None,
            None,
            &settings.fast_weights,
            &settings.surprise,
            None,
            false,
        )
        .expect("seed");
        assert!(outcome.seeded && outcome.allocated_slot);
        assert_eq!(outcome.threshold, None);
        assert!(outcome.capture, "the seed is always captured");
        assert_eq!(outcome.combined_surprise, None);
        assert_eq!(outcome.member_count, 0, "the first event is not a member");
        assert_eq!(state.slots.len(), 1);
        assert_eq!(state.slot_weights, vec![1.0]);
        assert_eq!(state.member_count, 0);

        // Second event near the seed: a member, cold-start gate, not surprising.
        let outcome = update_fast_weights(
            &mut state,
            &as_f32(&[0.98, 0.2, 0.0]),
            None,
            None,
            &settings.fast_weights,
            &settings.surprise,
            None,
            false,
        )
        .expect("second event");
        assert!(!outcome.seeded);
        assert_eq!(outcome.member_count, 1);
        assert_eq!(outcome.threshold, Some(0.55));
        assert!(
            !outcome.capture,
            "a near-duplicate is below the cold-start threshold"
        );
        assert!(outcome.semantic_surprise < 0.05);
    }

    #[test]
    fn known_subtopic_has_low_semantic_surprise() {
        let settings = dynamics_settings();
        // K=1 so an unknown topic cannot allocate a fresh slot: the test
        // measures the prediction against the known subtopic.
        let mut fast = settings.fast_weights.clone();
        fast.slots = 1;
        let mut state = test_cluster();
        update_fast_weights(
            &mut state,
            &as_f32(&[1.0, 0.0, 0.0]),
            None,
            None,
            &fast,
            &settings.surprise,
            None,
            false,
        )
        .expect("seed");

        let near = update_fast_weights(
            &mut state,
            &as_f32(&[1.0, 0.05, 0.0]),
            None,
            None,
            &fast,
            &settings.surprise,
            None,
            false,
        )
        .expect("known subtopic");
        assert!(
            near.semantic_surprise < 0.05,
            "a known subtopic must predict well: {}",
            near.semantic_surprise
        );

        let far = update_fast_weights(
            &mut state,
            &as_f32(&[0.0, 1.0, 0.0]),
            None,
            None,
            &fast,
            &settings.surprise,
            None,
            false,
        )
        .expect("unknown subtopic");
        assert!(
            far.semantic_surprise > 0.9,
            "an orthogonal subtopic is surprising: {}",
            far.semantic_surprise
        );
    }

    #[test]
    fn allocation_needs_capacity_and_a_low_similarity() {
        let settings = dynamics_settings();
        let mut fast = settings.fast_weights.clone();
        fast.slots = 2;
        let mut state = test_cluster();
        let run = |state: &mut ClusterState, embedding: [f64; 3]| {
            update_fast_weights(
                state,
                &as_f32(&embedding),
                None,
                None,
                &fast,
                &settings.surprise,
                None,
                false,
            )
            .expect("update")
        };

        run(&mut state, [1.0, 0.0, 0.0]);
        let second = run(&mut state, [0.0, 1.0, 0.0]);
        assert!(second.allocated_slot, "an orthogonal topic allocates");
        assert_eq!(second.slot_count, 2);

        // Capacity is full: a third orthogonal topic runs the Delta Rule.
        let third = run(&mut state, [0.0, 0.0, 1.0]);
        assert!(!third.allocated_slot, "no slot beyond K");
        assert_eq!(third.slot_count, 2);

        // A high-similarity event never allocates even with capacity left.
        let mut fast = settings.fast_weights.clone();
        fast.slots = 16;
        let mut state = test_cluster();
        update_fast_weights(
            &mut state,
            &as_f32(&[1.0, 0.0, 0.0]),
            None,
            None,
            &fast,
            &settings.surprise,
            None,
            false,
        )
        .expect("seed");
        let close = update_fast_weights(
            &mut state,
            &as_f32(&[1.0, 0.1, 0.0]),
            None,
            None,
            &fast,
            &settings.surprise,
            None,
            false,
        )
        .expect("close");
        assert!(!close.allocated_slot);
        assert_eq!(close.slot_count, 1);
    }

    #[test]
    fn welford_cold_start_then_dynamic_threshold() {
        let surprise = &dynamics_settings().surprise;
        let mut welford = update_welford(0.0, 0.0, 0, 0.6, surprise);
        assert_eq!(welford.count, 1);
        assert!((welford.mean - 0.6).abs() < 1e-12);
        assert_eq!(welford.std_dev, 0.0);
        assert_eq!(welford.threshold, 0.55, "cold start until min_members");

        for _ in 0..6 {
            welford = update_welford(welford.mean, welford.m2, welford.count, 0.6, surprise);
        }
        assert_eq!(welford.count, 7);
        assert_eq!(welford.threshold, 0.55);

        welford = update_welford(welford.mean, welford.m2, welford.count, 0.6, surprise);
        assert_eq!(welford.count, 8);
        assert!(
            (welford.threshold - 0.6).abs() < 1e-12,
            "zero variance -> mean: {}",
            welford.threshold
        );

        // Sample standard deviation of {0.2, 0.8} = 0.3 * sqrt(2).
        let mut welford = update_welford(0.0, 0.0, 0, 0.2, surprise);
        welford = update_welford(welford.mean, welford.m2, welford.count, 0.8, surprise);
        assert!((welford.mean - 0.5).abs() < 1e-12);
        assert!((welford.std_dev - 0.424_264_068_711_928_5).abs() < 1e-12);
        assert_eq!(welford.threshold, 0.55, "count 2 is still cold start");
    }

    #[test]
    fn momentum_biases_the_slot_update() {
        let settings = dynamics_settings();
        let mut fast = settings.fast_weights.clone();
        fast.slots = 16;
        let mut plain = test_cluster();
        let mut biased = plain.clone();
        for state in [&mut plain, &mut biased] {
            update_fast_weights(
                state,
                &as_f32(&[1.0, 0.0, 0.0]),
                None,
                None,
                &fast,
                &settings.surprise,
                None,
                false,
            )
            .expect("seed");
        }
        let event = as_f32(&[1.0, 0.2, 0.0]);
        update_fast_weights(
            &mut plain,
            &event,
            None,
            None,
            &fast,
            &settings.surprise,
            None,
            false,
        )
        .expect("plain");
        update_fast_weights(
            &mut biased,
            &event,
            None,
            None,
            &fast,
            &settings.surprise,
            Some(&as_f32(&[0.0, 1.0, 0.0])),
            false,
        )
        .expect("momentum");
        assert!(
            biased.slots[0][1] > plain.slots[0][1],
            "momentum must pull the slot toward its direction: {} vs {}",
            biased.slots[0][1],
            plain.slots[0][1]
        );
    }

    #[test]
    fn integrated_momentum_accumulates_and_gates_reflection() {
        let settings = dynamics_settings();
        let mut fast = settings.fast_weights.clone();
        // K=1 keeps the event on the known slot: the surprise stays structural
        // instead of being absorbed by a freshly allocated topic slot.
        fast.slots = 1;
        let mut state = test_cluster();
        let seed = update_fast_weights_with_momentum(
            &mut state,
            &as_f32(&[1.0, 0.0, 0.0]),
            None,
            None,
            0.0,
            0.0,
            &fast,
            &settings.surprise,
            &settings.momentum,
            &settings.top_down,
            false,
        )
        .expect("seed");
        assert!(seed.fast.seeded);
        assert!(seed.momentum.is_none(), "the seed has no momentum step");

        let mut reflected = false;
        let mut last = 0.0;
        for _ in 0..16 {
            // Coherent high-surprise events along the same direction: the
            // residual keeps pointing the same way, so α_align stays positive.
            let embedding = as_f32(&[1.0, 0.5, 0.0]);
            let outcome = update_fast_weights_with_momentum(
                &mut state,
                &embedding,
                Some(1.0),
                None,
                0.0,
                0.0,
                &fast,
                &settings.surprise,
                &settings.momentum,
                &settings.top_down,
                false,
            )
            .expect("coherent event");
            let momentum = outcome.momentum.expect("integrated momentum");
            assert!(momentum.momentum_acc.is_finite());
            last = momentum.momentum_acc;
            reflected |= momentum.reflection;
        }
        assert!(
            last > 0.65,
            "a coherent burst must reach the momentum gate: {last}"
        );
        assert!(reflected, "the reflection gate must eventually fire");
        assert!(!state.momentum_vec.is_empty());
        assert!(state.momentum_vec.iter().all(|value| value.is_finite()));
    }

    #[test]
    fn top_down_conflict_raises_the_momentum_accumulator() {
        let settings = dynamics_settings();
        let mut calm = test_cluster();
        let mut conflicted = test_cluster();
        for state in [&mut calm, &mut conflicted] {
            update_fast_weights(
                state,
                &as_f32(&[1.0, 0.0, 0.0]),
                None,
                None,
                &settings.fast_weights,
                &settings.surprise,
                None,
                false,
            )
            .expect("seed");
        }
        let event = as_f32(&[1.0, 0.3, 0.0]);
        let calm_outcome = update_fast_weights_with_momentum(
            &mut calm,
            &event,
            None,
            None,
            0.0,
            0.0,
            &settings.fast_weights,
            &settings.surprise,
            &settings.momentum,
            &settings.top_down,
            false,
        )
        .expect("calm");
        let conflicted_outcome = update_fast_weights_with_momentum(
            &mut conflicted,
            &event,
            None,
            None,
            1.0,
            0.0,
            &settings.fast_weights,
            &settings.surprise,
            &settings.momentum,
            &settings.top_down,
            false,
        )
        .expect("conflicted");
        assert!(
            conflicted_outcome
                .momentum
                .as_ref()
                .expect("momentum")
                .momentum_acc
                > calm_outcome
                    .momentum
                    .as_ref()
                    .expect("momentum")
                    .momentum_acc,
            "top-down conflict must raise m_t"
        );
    }

    #[test]
    fn integrated_momentum_never_escapes_finite_state() {
        let settings = dynamics_settings();
        let mut state = test_cluster();
        update_fast_weights(
            &mut state,
            &as_f32(&[1.0, 0.0, 0.0]),
            None,
            None,
            &settings.fast_weights,
            &settings.surprise,
            None,
            false,
        )
        .expect("seed");
        for step in 0..500 {
            let angle = step as f64 * 0.031;
            let embedding = as_f32(&[angle.cos(), angle.sin(), 0.4]);
            let outcome = update_fast_weights_with_momentum(
                &mut state,
                &embedding,
                Some(0.5),
                None,
                0.2,
                1.0,
                &settings.fast_weights,
                &settings.surprise,
                &settings.momentum,
                &settings.top_down,
                false,
            )
            .expect("stream");
            if let Some(momentum) = outcome.momentum {
                assert!(momentum.momentum_acc.is_finite());
                assert!(momentum.momentum_vec.iter().all(|value| value.is_finite()));
            }
        }
        assert!(state.momentum_acc.is_finite());
        assert!(state.momentum_vec.iter().all(|value| value.is_finite()));
    }

    #[test]
    fn degenerate_inputs_error_instead_of_nan() {
        let settings = dynamics_settings();
        let mut state = test_cluster();
        for embedding in [
            vec![0.0f32, 0.0, 0.0],
            vec![f32::NAN, 1.0, 0.0],
            vec![f32::INFINITY, 1.0, 0.0],
        ] {
            assert!(
                update_fast_weights(
                    &mut state,
                    &embedding,
                    None,
                    None,
                    &settings.fast_weights,
                    &settings.surprise,
                    None,
                    false,
                )
                .is_err(),
                "a directionless embedding must be rejected: {embedding:?}"
            );
        }

        // A huge f64 embedding normalizes cleanly (the f32 row is never fed inf).
        let huge = predict_slots(
            &[1.0e300, 1.0e300, 0.0],
            &[vec![1.0, 0.0, 0.0]],
            &[1.0],
            0.15,
        )
        .expect("huge values normalize");
        assert!(huge.prediction.iter().all(|value| value.is_finite()));
        assert!(huge.semantic_surprise.is_finite());

        // A long random stream never produces NaN/Inf.
        update_fast_weights(
            &mut state,
            &as_f32(&[1.0, 0.0, 0.0]),
            None,
            None,
            &settings.fast_weights,
            &settings.surprise,
            None,
            false,
        )
        .expect("seed");
        for step in 0..1_000 {
            let angle = step as f64 * 0.017;
            let embedding = as_f32(&[angle.cos(), angle.sin(), 0.3]);
            let outcome = update_fast_weights(
                &mut state,
                &embedding,
                Some(0.4),
                Some(&TicketSignal {
                    transition_weight: Some(0.2),
                    semantic: None,
                }),
                &settings.fast_weights,
                &settings.surprise,
                Some(&as_f32(&[0.0, 0.0, 1.0])),
                false,
            )
            .expect("finite stream");
            assert!(outcome.semantic_surprise.is_finite());
            assert!(outcome.combined_surprise.is_some_and(f64::is_finite));
            assert!(outcome.threshold.is_some_and(f64::is_finite));
        }
        assert!(state.slots.iter().flatten().all(|value| value.is_finite()));
        assert!(state.slot_weights.iter().all(|value| value.is_finite()));
        assert!(state.surprise_mean.is_finite() && state.surprise_m2.is_finite());
    }

    /// Deterministic LCG + Box-Muller, so the non-collapse test is stable on
    /// every platform without a `rand` dependency.
    struct Lcg(u32);

    impl Lcg {
        fn next(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            f64::from(self.0) / 4_294_967_296.0
        }

        fn gaussian(&mut self) -> f64 {
            let u = self.next().max(1e-12);
            let v = self.next();
            (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()
        }
    }

    #[test]
    fn mixed_two_topic_stream_keeps_slots_diverse_and_surprise_falls() {
        let settings = dynamics_settings();
        let dim = 32;
        let mut state = test_cluster();
        let mut rng = Lcg(42);
        let mut surprises: [Vec<f64>; 2] = [Vec::new(), Vec::new()];

        for step in 0..400 {
            let topic = step % 2;
            let mut event = vec![0.0; dim];
            event[topic] = 1.0;
            for value in &mut event {
                *value += 0.1 * rng.gaussian();
            }
            let outcome = update_fast_weights(
                &mut state,
                &as_f32(&event),
                None,
                None,
                &settings.fast_weights,
                &settings.surprise,
                None,
                false,
            )
            .expect("mixed stream");
            surprises[topic].push(outcome.semantic_surprise);
        }

        assert!(
            state.slots.len() >= 2,
            "two topics need at least two slots: {}",
            state.slots.len()
        );
        assert!(state.slots.iter().all(|slot| slot.len() == dim));
        assert!(state.slots.iter().flatten().all(|value| value.is_finite()));

        let mut sum = 0.0;
        let mut pairs = 0usize;
        for i in 0..state.slots.len() {
            for j in (i + 1)..state.slots.len() {
                sum += cos_f32(&state.slots[i], &state.slots[j]).abs();
                pairs += 1;
            }
        }
        let mean_pairwise = sum / pairs as f64;
        assert!(
            mean_pairwise < 0.5,
            "slots must stay diversified: mean |cos| = {mean_pairwise}"
        );

        let average = |values: &[f64]| values.iter().sum::<f64>() / values.len() as f64;
        let mut declines = Vec::new();
        for (topic, values) in surprises.iter().enumerate() {
            let first = average(&values[..10]);
            let last = average(&values[values.len() - 10..]);
            declines.push((first, last));
            assert!(
                last < first,
                "topic {topic} surprise must fall: {first} -> {last}"
            );
        }
        eprintln!(
            "[WQ9-T2.2] slots={} mean_pairwise_abs_cos={mean_pairwise:.4} \
             topic0 {:.4}->{:.4} topic1 {:.4}->{:.4}",
            state.slots.len(),
            declines[0].0,
            declines[0].1,
            declines[1].0,
            declines[1].1
        );
    }
}
