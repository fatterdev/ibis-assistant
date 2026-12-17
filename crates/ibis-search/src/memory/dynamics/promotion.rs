//! Weekly invariance promotion (`T4.1`): medium → slow when the evidence is
//! cross-contextual and stable. The pure gates live in [`super::tier`]; this
//! module loads the batch evidence (sessions, anchors, glial traces) and
//! writes the DB marker.
//!
//! No claim file is ever committed here: a git-owned claim remains an explicit
//! `memory_add`/bootstrap action (spec §2.3.5, "nessun auto-commit claim").
//! The pass only touches `memory.memory_tier`, `memory.promotion_score`,
//! `memory.decay_rate` and `memory.updated_at`.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use ibis_db::executor::{Executor, Vars};
use ibis_db::tables::MemoryTier;
use ibis_db::value::{RecordId, Value};

use super::tier::{default_decay_rate, invar_score, promotion_decision, InvarInput, PromotionGate};
use super::{DynamicsSettings, PromotionSettings};
use crate::error::{Result, SearchError};
use crate::rows;
use crate::search::SearchService;
use ibis_decide::{decide, DecisionOutcome, DecisionPolicy};

use promotion_domain::{PromotionConclusion, PromotionDomain, PromotionFacts, PromotionRecorder};

/// Rows per promotion transaction.
pub const DEFAULT_PROMOTION_BATCH: usize = 500;

/// What one promotion pass did.
///
/// WQ-13 C2: the report owns the tense `memory_reflect` envelopes
/// (`tense_tasks`), so it is no longer `Copy`. Every pre-C2 field and count is
/// unchanged.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PromotionReport {
    pub scanned: usize,
    pub promoted: usize,
    pub pinned: usize,
    pub not_enough_sessions: usize,
    pub not_enough_anchors: usize,
    pub residual_surprise: usize,
    pub low_confidence: usize,
    pub kind_ineligible: usize,
    /// WQ-13 C2: the tense cases (`LowConfidence` where the invariance score
    /// clears the confidence threshold). The caller queues one decision task
    /// per envelope; the pass never promotes them. Additive and defaulted so
    /// pre-C2 consumers keep decoding.
    #[serde(default)]
    pub tense_tasks: Vec<PromotionTaskEnvelope>,
    pub batches: usize,
    pub elapsed_ms: u128,
}

/// WQ-13 C2: the `memory_reflect` abstention the promotion pass buffers for a
/// tense case. The dynamics maintenance loop (the task-store owner) turns it
/// into a queued decision task; the pass itself is I/O-free apart from the
/// tier write it already owns.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PromotionTaskEnvelope {
    /// The memory the abstention is about.
    pub memory_id: String,
    /// The memory's repo (`memory.project`); empty when the row has none.
    pub project: String,
    /// `promotion:<memory-id>`.
    pub subject: String,
    /// The tension reason (score clears the threshold, confidence does not).
    pub reason: String,
    /// The abstention policy (`task`).
    pub policy: String,
    /// The JSON brief: the facts, the invariants, the gate and the undo.
    pub evidence: String,
}

fn record_value(id: &str) -> Result<Value> {
    if !ibis_db::ids::is_safe_record_id(id) {
        return Err(SearchError::other(format!(
            "promotion pass: unsafe record id {id:?}"
        )));
    }
    let (table, key) = id
        .split_once(':')
        .ok_or_else(|| SearchError::other(format!("promotion pass: malformed record id {id:?}")))?;
    Ok(Value::RecordId(RecordId::new(
        table,
        key.trim_matches(|c| c == '\u{27e8}' || c == '\u{27e9}'),
    )))
}

fn record_array(ids: &[String]) -> Result<Value> {
    Ok(Value::from_t(
        ids.iter()
            .map(|id| record_value(id))
            .collect::<Result<Vec<_>>>()?,
    ))
}

fn string_of(value: &Value) -> String {
    rows::scalar_string(value)
}

fn float_of(value: &Value, default: f64) -> f64 {
    rows::numeric_float_opt(value).unwrap_or(default)
}

async fn table_ids(exec: &dyn Executor, sql: &str, what: &str) -> Result<Vec<String>> {
    let outcome = exec
        .execute(sql)
        .await
        .map_err(|e| SearchError::other(format!("promotion pass: {what} id scan: {e}")))?;
    Ok(rows::normalize_rows(&outcome)
        .unwrap_or_default()
        .iter()
        .map(rows::record_id)
        .filter(|id| !id.is_empty())
        .collect())
}

fn chunks(ids: &[String], size: usize) -> impl Iterator<Item = &[String]> {
    ids.chunks(size.max(1))
}

/// Distinct non-empty sessions + total access rows per memory.
fn session_counts(outcome: &ibis_db::executor::QueryOutcome) -> HashMap<String, (usize, usize)> {
    let mut sessions: HashMap<String, HashSet<String>> = HashMap::new();
    let mut rows_count: HashMap<String, usize> = HashMap::new();
    let rows_values = rows::normalize_rows(outcome).unwrap_or_default();
    for row in rows::object_rows(&rows_values) {
        let id = rows::record_id(rows::field(row, "memory"));
        if id.is_empty() {
            continue;
        }
        *rows_count.entry(id.clone()).or_insert(0) += 1;
        let session = string_of(rows::field(row, "session_key"));
        if session.trim().is_empty() {
            continue;
        }
        sessions.entry(id).or_default().insert(session);
    }
    rows_count
        .into_iter()
        .map(|(id, rows)| {
            let distinct = sessions.get(&id).map(HashSet::len).unwrap_or(0);
            (id, (distinct, rows))
        })
        .collect()
}

/// Distinct anchors + glial sum/count of the memory's structural edges.
fn anchor_evidence(
    outcome: &ibis_db::executor::QueryOutcome,
) -> HashMap<String, (usize, f64, usize)> {
    let mut anchors: HashMap<String, HashSet<String>> = HashMap::new();
    let mut glial: HashMap<String, (f64, usize)> = HashMap::new();
    let rows_values = rows::normalize_rows(outcome).unwrap_or_default();
    for row in rows::object_rows(&rows_values) {
        let id = rows::record_id(rows::field(row, "in"));
        if id.is_empty() {
            continue;
        }
        let anchor = rows::record_id(rows::field(row, "out"));
        if !anchor.is_empty() {
            anchors.entry(id.clone()).or_default().insert(anchor);
        }
        let trace = float_of(rows::field(row, "glial_trace"), 0.0);
        let entry = glial.entry(id).or_insert((0.0, 0));
        entry.0 += trace;
        entry.1 += 1;
    }
    let mut out: HashMap<String, (usize, f64, usize)> = HashMap::new();
    for (id, set) in anchors {
        out.insert(id, (set.len(), 0.0, 0));
    }
    for (id, (sum, count)) in glial {
        out.entry(id)
            .and_modify(|(_, sum_ref, count_ref)| {
                *sum_ref = sum;
                *count_ref = count;
            })
            .or_insert((0, sum, count));
    }
    out
}

/// Mean glial trace of `co_activated` edges (they carry no anchors).
fn coactivation_glial(outcome: &ibis_db::executor::QueryOutcome) -> HashMap<String, (f64, usize)> {
    let mut glial: HashMap<String, (f64, usize)> = HashMap::new();
    let rows_values = rows::normalize_rows(outcome).unwrap_or_default();
    for row in rows::object_rows(&rows_values) {
        let id = rows::record_id(rows::field(row, "in"));
        if id.is_empty() {
            continue;
        }
        let trace = float_of(rows::field(row, "glial_trace"), 0.0);
        let entry = glial.entry(id).or_insert((0.0, 0));
        entry.0 += trace;
        entry.1 += 1;
    }
    glial
}

struct PromotionUpdate {
    id: String,
    score: f64,
    decay_rate: f64,
}

fn update_sql(updates: &[PromotionUpdate]) -> Result<(String, Vars)> {
    let mut vars = Vars::new();
    let mut sql = String::from("BEGIN TRANSACTION;\n");
    for (index, update) in updates.iter().enumerate() {
        // The ids came from a validated batch; validate again so this builder
        // is safe on its own (defense in depth, F-002 identifier rule).
        record_value(&update.id)?;
        vars.insert(format!("s{index}"), Value::from_t(update.score));
        vars.insert(format!("r{index}"), Value::from_t(update.decay_rate));
        sql.push_str(&format!(
            "UPDATE {} SET memory_tier = 'slow', promotion_score = $s{index}, \
             decay_rate = $r{index}, updated_at = time::now() \
             WHERE memory_tier = 'medium' AND pinned = false;\n",
            update.id
        ));
    }
    sql.push_str("COMMIT TRANSACTION;");
    Ok((sql, vars))
}

/// WQ-13 C2: the promotion decision domain.
///
/// The pass keeps the candidate scan, the batch evidence reads, the tier write
/// and the report counts; the domain turns one candidate into raw facts,
/// enforces the tier/pin/status/kind/no-evidence laws, and records a rationale
/// and an undo. `promotion_decision`/`invar_score` stay the deterministic
/// core: the judgement calls them, and every hard invariant forces the same
/// gate they would return for that case.
///
/// The tense case (the aggregate score says promote, the confidence gate says
/// no) buffers a `memory_reflect` decision envelope; the caller queues it and
/// does not promote. The domain never writes the store and never commits a
/// claim.
mod promotion_domain {
    use ibis_db::tables::MemoryTier;
    use ibis_decide::{
        Brief, Confidence, DecisionDomain, Evidence, EvidenceValue, HardHit, Invariant, Judgement,
        Recorder, ReversibleBy, Task, Tension, Verdict,
    };

    use super::super::tier::{
        finite_unit, promotion_decision, InvarInput, PromotionDecision, PromotionGate,
        PROMOTION_KINDS,
    };
    use super::super::PromotionSettings;
    use super::PromotionTaskEnvelope;

    /// The domain conclusion: the existing decision plus its score.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub(super) struct PromotionConclusion {
        pub(super) promote: bool,
        pub(super) gate: PromotionGate,
        pub(super) score: f64,
    }

    /// Raw facts for one candidate. No `decay_rate`: the tier write is the
    /// caller's detail, never a promotion input.
    #[derive(Debug, Clone, PartialEq)]
    pub(super) struct PromotionFacts {
        pub(super) memory_id: String,
        pub(super) tier: String,
        pub(super) status: String,
        pub(super) kind: String,
        pub(super) pinned: bool,
        pub(super) store: String,
        pub(super) details: String,
        pub(super) distinct_sessions: usize,
        pub(super) distinct_anchors: usize,
        pub(super) access_count: usize,
        pub(super) glial_trace_mean: f64,
        pub(super) residual_surprise: f64,
        pub(super) confidence: f64,
        pub(super) invar_score: f64,
        /// The memory's repo, for the tense task envelope. Not evidence.
        pub(super) project: String,
    }

    impl PromotionFacts {
        /// The brief's evidence, in the fixed order of the C2 contract: the 13
        /// facts, with `invar_score` as a score carrying its method.
        fn evidence(&self, observed_at: u64) -> Vec<Evidence> {
            vec![
                Evidence::fact("tier", "memory", observed_at, self.tier.as_str()),
                Evidence::fact("status", "memory", observed_at, self.status.as_str()),
                Evidence::fact("kind", "memory", observed_at, self.kind.as_str()),
                Evidence::fact("pinned", "memory", observed_at, bool_fact(self.pinned)),
                Evidence::fact("store", "memory", observed_at, self.store.as_str()),
                Evidence::fact("details", "memory", observed_at, self.details.as_str()),
                Evidence::fact(
                    "distinct_sessions",
                    "memory_access",
                    observed_at,
                    self.distinct_sessions.to_string(),
                ),
                Evidence::fact(
                    "distinct_anchors",
                    "derived_from",
                    observed_at,
                    self.distinct_anchors.to_string(),
                ),
                Evidence::fact(
                    "access_count",
                    "memory_access",
                    observed_at,
                    self.access_count.to_string(),
                ),
                Evidence::fact(
                    "glial_trace_mean",
                    "synapse",
                    observed_at,
                    self.glial_trace_mean.to_string(),
                ),
                Evidence::fact(
                    "residual_surprise",
                    "memory",
                    observed_at,
                    self.residual_surprise.to_string(),
                ),
                Evidence::fact(
                    "confidence",
                    "memory",
                    observed_at,
                    self.confidence.to_string(),
                ),
                Evidence::score(
                    "invar_score",
                    "tier",
                    observed_at,
                    self.invar_score,
                    "invar_score/§2.3.5",
                ),
            ]
        }
    }

    /// One domain per candidate: facts in, conclusion out.
    pub(super) struct PromotionDomain<'a> {
        facts: &'a PromotionFacts,
        criteria: &'a PromotionSettings,
        invariants: Vec<Invariant<PromotionConclusion>>,
    }

    impl<'a> PromotionDomain<'a> {
        pub(super) fn new(facts: &'a PromotionFacts, criteria: &'a PromotionSettings) -> Self {
            Self {
                facts,
                criteria,
                invariants: vec![
                    Invariant::hard(
                        "not_medium",
                        "only a medium memory is a promotion candidate; every other tier is \
                         already settled",
                        not_medium,
                    ),
                    Invariant::hard(
                        "pinned_never_promotes",
                        "a pinned memory is already fully weighted; promotion must never rewrite \
                         its tier behind the owner's back",
                        pinned_never_promotes,
                    ),
                    Invariant::hard(
                        "status_current",
                        "only a current memory is promoted; an archived/stale row keeps its tier",
                        status_current,
                    ),
                    Invariant::hard(
                        "kind_eligible",
                        "only the §2.3.5 kinds are promoted; a fact/observation is not an \
                         invariant",
                        kind_eligible,
                    ),
                    Invariant::hard(
                        "no_promotion_without_evidence",
                        "zero sessions, zero anchors and zero access is no evidence at all; the \
                         row cannot promote on confidence alone",
                        no_promotion_without_evidence,
                    ),
                ],
            }
        }
    }

    impl DecisionDomain for PromotionDomain<'_> {
        type Conclusion = PromotionConclusion;

        fn collect(&self) -> Brief {
            Brief::new(
                self.facts.memory_id.clone(),
                self.facts.evidence(observed_at()),
                tension(self.facts, self.criteria),
            )
        }

        fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
            &self.invariants
        }

        fn judge(&self, brief: &Brief) -> Judgement<Self::Conclusion> {
            let decision = promotion_decision(
                MemoryTier::parse(fact(brief, "tier")),
                fact(brief, "status"),
                fact(brief, "kind"),
                &input_from_brief(brief),
                self.criteria,
            );
            Judgement {
                conclusion: PromotionConclusion {
                    promote: decision.promote,
                    gate: decision.gate,
                    score: decision.score,
                },
                confidence: Confidence::Certain,
                rationale: rationale(brief, self.criteria, &decision),
                reversible_by: undo(&decision),
            }
        }
    }

    /// One recorder per candidate: logs the decision and buffers the tense
    /// `memory_reflect` envelope. It never writes the store.
    pub(super) struct PromotionRecorder<'a> {
        facts: &'a PromotionFacts,
        criteria: &'a PromotionSettings,
        buffered: Option<PromotionTaskEnvelope>,
        observed_at: u64,
    }

    impl<'a> PromotionRecorder<'a> {
        pub(super) fn new(facts: &'a PromotionFacts, criteria: &'a PromotionSettings) -> Self {
            Self {
                facts,
                criteria,
                buffered: None,
                observed_at: observed_at(),
            }
        }

        /// The envelope the caller must queue, if the decision was the tense
        /// abstention.
        pub(super) fn take_task(&mut self) -> Option<PromotionTaskEnvelope> {
            self.buffered.take()
        }

        fn buffer(&mut self, task: &Task) {
            let evidence = task_evidence_json(task, self.facts, self.criteria);
            self.buffered = Some(PromotionTaskEnvelope {
                memory_id: self.facts.memory_id.clone(),
                project: self.facts.project.trim().to_string(),
                subject: format!("promotion:{}", self.facts.memory_id),
                reason: task.reason.clone(),
                policy: task.policy.as_str().to_string(),
                evidence,
            });
        }
    }

    impl Recorder<PromotionConclusion> for PromotionRecorder<'_> {
        fn record_verdict(&mut self, verdict: &Verdict<PromotionConclusion>) {
            tracing::debug!(
                target: "promotion_pass",
                subject = %format!("promotion:{}", self.facts.memory_id),
                outcome = "verdict",
                promote = verdict.conclusion.promote,
                gate = verdict.conclusion.gate.as_str(),
                score = verdict.conclusion.score,
                confidence = confidence_name(verdict.confidence),
                rationale = %verdict.rationale,
                evidence = ?self.facts.evidence(self.observed_at),
                invariants = ?verdict.invariants_applied,
                reversible_by = ?verdict.reversible_by,
                tense_task = false,
                "memory.promotion.decision"
            );
        }

        fn record_task(&mut self, task: &Task) {
            self.buffer(task);
            tracing::debug!(
                target: "promotion_pass",
                subject = %format!("promotion:{}", self.facts.memory_id),
                outcome = "task",
                promote = false,
                gate = PromotionGate::LowConfidence.as_str(),
                score = self.facts.invar_score,
                policy = task.policy.as_str(),
                reason = %task.reason,
                evidence = ?task.brief.evidence,
                invariants = ?task.invariants_applied,
                reversible_by = "no tier write; resolve or dismiss the memory_reflect task",
                tense_task = self.buffered.is_some(),
                "memory.promotion.decision"
            );
        }
    }

    /// The only tense case: every earlier gate passes, the confidence gate
    /// fails, and the aggregate invariance score would have promoted.
    fn tension(facts: &PromotionFacts, criteria: &PromotionSettings) -> Tension {
        if MemoryTier::parse(&facts.tier) != MemoryTier::Medium || facts.pinned {
            return Tension::Quiet;
        }
        let status = facts.status.trim();
        if !status.is_empty() && !status.eq_ignore_ascii_case("current") {
            return Tension::Quiet;
        }
        if !is_eligible_kind(&facts.kind) {
            return Tension::Quiet;
        }
        if facts.distinct_sessions < criteria.min_sessions.max(1) {
            return Tension::Quiet;
        }
        let anchors_ok = facts.distinct_anchors >= criteria.min_anchors.max(1);
        let glial_ok = facts.access_count >= criteria.min_access_count.max(1)
            && finite_unit(facts.glial_trace_mean) >= finite_unit(criteria.min_glial_trace);
        if !anchors_ok && !glial_ok {
            return Tension::Quiet;
        }
        if !facts.residual_surprise.is_finite()
            || finite_unit(facts.residual_surprise) > finite_unit(criteria.residual_surprise_max)
        {
            return Tension::Quiet;
        }
        let min_confidence = finite_unit(criteria.min_confidence);
        if finite_unit(facts.confidence) >= min_confidence {
            return Tension::Quiet;
        }
        if facts.invar_score >= min_confidence {
            Tension::Tense {
                reason: format!(
                    "the invariance score {:.3} clears the confidence threshold {:.3} but the \
                     row confidence {:.3} does not; the aggregate says promote and the \
                     confidence gate says no",
                    facts.invar_score, min_confidence, facts.confidence,
                ),
            }
        } else {
            Tension::Quiet
        }
    }

    fn not_medium(brief: &Brief) -> Option<HardHit<PromotionConclusion>> {
        if MemoryTier::parse(fact(brief, "tier")) == MemoryTier::Medium {
            return None;
        }
        Some(forced(
            brief,
            PromotionGate::NotMedium,
            format!(
                "the row tier is `{}`, not `medium`; only a medium memory is a promotion \
                 candidate",
                fact(brief, "tier"),
            ),
        ))
    }

    fn pinned_never_promotes(brief: &Brief) -> Option<HardHit<PromotionConclusion>> {
        if MemoryTier::parse(fact(brief, "tier")) != MemoryTier::Medium
            || !fact_bool(brief, "pinned")
        {
            return None;
        }
        Some(forced(
            brief,
            PromotionGate::Pinned,
            format!(
                "the row is pinned (kind `{}`, store `{}`); a pinned memory is already fully \
                 weighted and never promotes",
                fact(brief, "kind"),
                or_none(fact(brief, "store")),
            ),
        ))
    }

    fn status_current(brief: &Brief) -> Option<HardHit<PromotionConclusion>> {
        if MemoryTier::parse(fact(brief, "tier")) != MemoryTier::Medium
            || fact_bool(brief, "pinned")
        {
            return None;
        }
        let status = fact(brief, "status").trim();
        if status.is_empty() || status.eq_ignore_ascii_case("current") {
            return None;
        }
        Some(forced(
            brief,
            PromotionGate::NotCurrent,
            format!("the status is `{status}`, not `current`; the tier is kept"),
        ))
    }

    fn kind_eligible(brief: &Brief) -> Option<HardHit<PromotionConclusion>> {
        if MemoryTier::parse(fact(brief, "tier")) != MemoryTier::Medium
            || fact_bool(brief, "pinned")
        {
            return None;
        }
        let status = fact(brief, "status").trim();
        if !status.is_empty() && !status.eq_ignore_ascii_case("current") {
            return None;
        }
        if is_eligible_kind(fact(brief, "kind")) {
            return None;
        }
        Some(forced(
            brief,
            PromotionGate::KindIneligible,
            format!(
                "the kind `{}` is outside PROMOTION_KINDS; a non-invariant row keeps its tier",
                fact(brief, "kind"),
            ),
        ))
    }

    fn no_promotion_without_evidence(brief: &Brief) -> Option<HardHit<PromotionConclusion>> {
        if MemoryTier::parse(fact(brief, "tier")) != MemoryTier::Medium
            || fact_bool(brief, "pinned")
        {
            return None;
        }
        let status = fact(brief, "status").trim();
        if !status.is_empty() && !status.eq_ignore_ascii_case("current") {
            return None;
        }
        if !is_eligible_kind(fact(brief, "kind")) {
            return None;
        }
        if fact_usize(brief, "distinct_sessions") != 0
            || fact_usize(brief, "distinct_anchors") != 0
            || fact_usize(brief, "access_count") != 0
        {
            return None;
        }
        Some(forced(
            brief,
            PromotionGate::NotEnoughSessions,
            "the row has zero sessions, zero anchors and zero access; there is no evidence to \
             promote on"
                .to_string(),
        ))
    }

    fn forced(brief: &Brief, gate: PromotionGate, detail: String) -> HardHit<PromotionConclusion> {
        HardHit {
            detail,
            conclusion: PromotionConclusion {
                promote: false,
                gate,
                score: score_of(brief),
            },
            reversible_by: ReversibleBy::None,
        }
    }

    fn rationale(
        brief: &Brief,
        criteria: &PromotionSettings,
        decision: &PromotionDecision,
    ) -> String {
        let sessions = fact_usize(brief, "distinct_sessions");
        let anchors = fact_usize(brief, "distinct_anchors");
        let access = fact_usize(brief, "access_count");
        let glial = fact_f64(brief, "glial_trace_mean");
        let residual = fact_f64(brief, "residual_surprise");
        let confidence = fact_f64(brief, "confidence");
        let score = decision.score;
        let min_sessions = criteria.min_sessions.max(1);
        let min_anchors = criteria.min_anchors.max(1);
        let min_access = criteria.min_access_count.max(1);
        let min_glial = finite_unit(criteria.min_glial_trace);
        let residual_max = finite_unit(criteria.residual_surprise_max);
        let min_confidence = finite_unit(criteria.min_confidence);
        match decision.gate {
            PromotionGate::Promoted => format!(
                "the invariance score {score:.3} clears min_confidence {min_confidence:.3}: \
                 {sessions} distinct sessions (min {min_sessions}), {anchors} anchors (min \
                 {min_anchors}) or {access} accesses / glial mean {glial:.3} (min {min_access}/\
                 {min_glial:.3}), residual surprise {residual:.3} <= {residual_max:.3}, \
                 confidence {confidence:.3} >= {min_confidence:.3}; the row is `medium`/`current` \
                 and its kind is eligible"
            ),
            PromotionGate::NotMedium => format!(
                "the row tier is `{}`, not `medium`; only a medium memory is a promotion \
                 candidate",
                fact(brief, "tier"),
            ),
            PromotionGate::Pinned => format!(
                "the row is pinned (kind `{}`, store `{}`); a pinned memory is already fully \
                 weighted and never promotes",
                fact(brief, "kind"),
                or_none(fact(brief, "store")),
            ),
            PromotionGate::NotCurrent => format!(
                "the status `{}` is not `current`; the tier is kept",
                fact(brief, "status"),
            ),
            PromotionGate::KindIneligible => format!(
                "the kind `{}` is outside PROMOTION_KINDS; a non-invariant row keeps its tier",
                fact(brief, "kind"),
            ),
            PromotionGate::NotEnoughSessions => format!(
                "distinct sessions {sessions} < min_sessions {min_sessions}; the row has not \
                 been seen across enough conversations"
            ),
            PromotionGate::NotEnoughAnchors => format!(
                "anchors {anchors} < min_anchors {min_anchors} and the access/glial branch fails \
                 ({access} accesses < {min_access} or glial mean {glial:.3} < {min_glial:.3}); \
                 the evidence is not cross-contextual enough"
            ),
            PromotionGate::ResidualSurprise => {
                if !residual.is_finite() {
                    "residual surprise is non-finite; stability credit is refused and the row \
                     is kept"
                        .to_string()
                } else {
                    format!(
                        "residual surprise {residual:.3} > {residual_max:.3}; the row is still \
                         too surprising to promote"
                    )
                }
            }
            PromotionGate::LowConfidence => format!(
                "confidence {confidence:.3} < min_confidence {min_confidence:.3} (the invariance \
                 score is {score:.3}); the confidence gate keeps the row"
            ),
        }
    }

    fn undo(decision: &PromotionDecision) -> ReversibleBy {
        if decision.promote {
            ReversibleBy::action(
                "set `memory_tier` back to `medium`, `promotion_score`/`decay_rate` to the \
                 previous values, and `updated_at` back to the previous timestamp",
            )
        } else {
            ReversibleBy::None
        }
    }

    fn input_from_brief(brief: &Brief) -> InvarInput {
        InvarInput {
            distinct_sessions: fact_usize(brief, "distinct_sessions"),
            distinct_anchors: fact_usize(brief, "distinct_anchors"),
            access_count: fact_usize(brief, "access_count"),
            glial_trace_mean: fact_f64(brief, "glial_trace_mean"),
            residual_surprise: fact_f64(brief, "residual_surprise"),
            confidence: fact_f64(brief, "confidence"),
            pinned: fact_bool(brief, "pinned"),
        }
    }

    fn task_evidence_json(
        task: &Task,
        facts: &PromotionFacts,
        criteria: &PromotionSettings,
    ) -> String {
        let evidence: Vec<serde_json::Value> = task
            .brief
            .evidence
            .iter()
            .map(|evidence| match &evidence.payload {
                EvidenceValue::Fact(value) => serde_json::json!({
                    "kind": evidence.kind,
                    "source": evidence.source,
                    "observed_at": evidence.observed_at,
                    "fact": value,
                }),
                EvidenceValue::Score { value, method } => serde_json::json!({
                    "kind": evidence.kind,
                    "source": evidence.source,
                    "observed_at": evidence.observed_at,
                    "score": value,
                    "method": method,
                }),
            })
            .collect();
        let invariants: Vec<serde_json::Value> = task
            .invariants_applied
            .iter()
            .map(|invariant| {
                serde_json::json!({
                    "id": invariant.id,
                    "severity": format!("{:?}", invariant.severity),
                    "rationale": invariant.rationale,
                    "detail": invariant.detail,
                    "forced": invariant.forced,
                })
            })
            .collect();
        serde_json::json!({
            "subject": task.subject,
            "memory": facts.memory_id,
            "project": facts.project,
            "brief_reason": task.reason,
            "policy": task.policy.as_str(),
            "tension": "tense",
            "tension_reason": task.brief.tension_reason(),
            "evidence": evidence,
            "invariants": invariants,
            "gate": PromotionGate::LowConfidence.as_str(),
            "score": facts.invar_score,
            "confidence": facts.confidence,
            "min_confidence": criteria.min_confidence,
            "undo": "no tier write; resolve or dismiss the memory_reflect task",
        })
        .to_string()
    }

    fn fact<'a>(brief: &'a Brief, kind: &str) -> &'a str {
        brief.fact(kind).unwrap_or_default()
    }

    fn fact_bool(brief: &Brief, kind: &str) -> bool {
        fact(brief, kind).eq_ignore_ascii_case("true")
    }

    fn fact_usize(brief: &Brief, kind: &str) -> usize {
        fact(brief, kind).trim().parse().unwrap_or(0)
    }

    fn fact_f64(brief: &Brief, kind: &str) -> f64 {
        fact(brief, kind).trim().parse().unwrap_or(0.0)
    }

    fn score_of(brief: &Brief) -> f64 {
        brief
            .evidence
            .iter()
            .find_map(|evidence| match (&evidence.kind[..], &evidence.payload) {
                ("invar_score", EvidenceValue::Score { value, .. }) => Some(*value),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn is_eligible_kind(kind: &str) -> bool {
        PROMOTION_KINDS
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(kind.trim()))
    }

    fn or_none(value: &str) -> &str {
        if value.trim().is_empty() {
            "(none)"
        } else {
            value
        }
    }

    fn bool_fact(value: bool) -> &'static str {
        if value {
            "true"
        } else {
            "false"
        }
    }

    fn confidence_name(confidence: Confidence) -> &'static str {
        match confidence {
            Confidence::Certain => "certain",
            Confidence::Probable => "probable",
            Confidence::Uncertain => "uncertain",
        }
    }

    fn observed_at() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or_default()
    }
}

impl SearchService {
    /// Runs one invariance-promotion pass. The caller gates on
    /// `memory.dynamics.promotion` + enforce and the weekly cadence.
    ///
    /// Shadow/off is a no-op: no query, no write. The pass never commits a
    /// claim file (the git store is an explicit owner action).
    pub async fn promotion_pass(&self, batch: usize) -> Result<PromotionReport> {
        if !self.dynamics.is_enforce() || !self.dynamics.promotion {
            return Ok(PromotionReport::default());
        }
        let db = self.require_db()?;
        let settings: &DynamicsSettings = &self.dynamics;
        let criteria: &PromotionSettings = &settings.promotion_criteria;
        let batch = if batch == 0 {
            DEFAULT_PROMOTION_BATCH
        } else {
            batch
        };
        let started = Instant::now();
        let mut report = PromotionReport::default();
        // Only eligible kinds are candidates: the pure gate still re-checks
        // the kind, but the scan never walks the fact/reasoning population.
        let ids = table_ids(
            db.as_ref(),
            "SELECT VALUE id FROM memory WHERE memory_tier = 'medium' \
             AND status = 'current' \
             AND kind IN ['decision','fix','constraint','rule','gotcha','design'] \
             ORDER BY id;",
            "memory",
        )
        .await?;
        for chunk in chunks(&ids, batch) {
            let mut vars = Vars::new();
            vars.insert("ids".to_string(), record_array(chunk)?);
            let outcome = db
                .smart_query(
                    // WQ-13 C2: `store`/`details` complete the fact set and
                    // `project` gives the tense task its repo. The scan above
                    // is unchanged.
                    "SELECT id, kind, status, confidence, access_count, residual_surprise, \
                     memory_tier, decay_rate, pinned, store, details, project FROM memory \
                     WHERE id IN $ids;",
                    vars.clone(),
                )
                .await
                .map_err(|e| SearchError::other(format!("promotion pass: memory batch: {e}")))?;
            let sessions = db
                .smart_query(
                    "SELECT memory, session_key FROM memory_access \
                     WHERE memory IN $ids AND session_key != NONE;",
                    vars.clone(),
                )
                .await
                .map_err(|e| SearchError::other(format!("promotion pass: sessions: {e}")))?;
            let anchors = db
                .smart_query(
                    "SELECT in, out, glial_trace FROM derived_from WHERE in IN $ids;",
                    vars.clone(),
                )
                .await
                .map_err(|e| SearchError::other(format!("promotion pass: anchors: {e}")))?;
            let coactivated = db
                .smart_query(
                    "SELECT in, glial_trace FROM co_activated WHERE in IN $ids;",
                    vars,
                )
                .await
                .map_err(|e| SearchError::other(format!("promotion pass: synapses: {e}")))?;
            let session_counts = session_counts(&sessions);
            let anchor_evidence = anchor_evidence(&anchors);
            let coactivation_glial = coactivation_glial(&coactivated);
            let mut updates = Vec::new();
            let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
            for row in rows::object_rows(&rows_values) {
                let id = rows::record_id(rows::field(row, "id"));
                if id.is_empty() {
                    continue;
                }
                report.scanned += 1;
                let tier = MemoryTier::parse(&string_of(rows::field(row, "memory_tier")));
                let status = string_of(rows::field(row, "status"));
                let kind = string_of(rows::field(row, "kind"));
                let (sessions, log_rows) = session_counts.get(&id).copied().unwrap_or((0, 0));
                let (anchors, derived_sum, derived_count) =
                    anchor_evidence.get(&id).copied().unwrap_or((0, 0.0, 0));
                let (co_sum, co_count) = coactivation_glial.get(&id).copied().unwrap_or((0.0, 0));
                let total_edges = derived_count + co_count;
                let glial_mean = if total_edges > 0 {
                    (derived_sum + co_sum) / total_edges as f64
                } else {
                    0.0
                };
                let row_access_count = float_of(rows::field(row, "access_count"), 0.0) as usize;
                let pinned = matches!(rows::field(row, "pinned"), Value::Bool(true));
                let input = InvarInput {
                    distinct_sessions: sessions,
                    distinct_anchors: anchors,
                    access_count: row_access_count.max(log_rows),
                    glial_trace_mean: glial_mean,
                    residual_surprise: float_of(rows::field(row, "residual_surprise"), 1.0),
                    confidence: float_of(rows::field(row, "confidence"), 0.0),
                    pinned,
                };
                let facts = PromotionFacts {
                    memory_id: id.clone(),
                    tier: string_of(rows::field(row, "memory_tier")),
                    status: status.clone(),
                    kind: kind.clone(),
                    pinned,
                    store: string_of(rows::field(row, "store")),
                    details: crate::memory::details::details_json_from_value(rows::field(
                        row, "details",
                    ))
                    .to_string(),
                    distinct_sessions: input.distinct_sessions,
                    distinct_anchors: input.distinct_anchors,
                    access_count: input.access_count,
                    glial_trace_mean: input.glial_trace_mean,
                    residual_surprise: input.residual_surprise,
                    confidence: input.confidence,
                    invar_score: invar_score(&input),
                    project: rows::record_id(rows::field(row, "project")),
                };
                let domain = PromotionDomain::new(&facts, criteria);
                let mut recorder = PromotionRecorder::new(&facts, criteria);
                let outcome = decide(&domain, DecisionPolicy::deterministic(), &mut recorder)
                    .map_err(|error| {
                        SearchError::other(format!("promotion decision for {id}: {error}"))
                    })?;
                let conclusion = match outcome {
                    DecisionOutcome::Verdict(verdict) => verdict.conclusion,
                    DecisionOutcome::Task(task) => {
                        // The only tense case is the low-confidence/score
                        // contradiction. The caller does not promote; it
                        // queues the recorder's decision task and counts the
                        // existing LowConfidence gate, exactly as before.
                        let decision = promotion_decision(tier, &status, &kind, &input, criteria);
                        if decision.gate != PromotionGate::LowConfidence {
                            return Err(SearchError::other(format!(
                                "promotion abstained for {id} outside the low-confidence tense \
                                 case: {}",
                                task.reason
                            )));
                        }
                        if let Some(envelope) = recorder.take_task() {
                            report.tense_tasks.push(envelope);
                        } else {
                            return Err(SearchError::other(format!(
                                "promotion abstained for {id} but buffered no decision task"
                            )));
                        }
                        PromotionConclusion {
                            promote: false,
                            gate: decision.gate,
                            score: decision.score,
                        }
                    }
                };
                match conclusion.gate {
                    PromotionGate::Promoted => {
                        let current_rate = float_of(rows::field(row, "decay_rate"), 0.02);
                        // Keep a custom rate; the spec's medium default moves
                        // to the slow default (the backfill's 0.02 → 0.002).
                        let decay_rate = if (current_rate - 0.02).abs() < 1e-9 {
                            default_decay_rate(MemoryTier::Slow)
                        } else {
                            current_rate
                        };
                        report.promoted += 1;
                        updates.push(PromotionUpdate {
                            id,
                            score: conclusion.score,
                            decay_rate,
                        });
                    }
                    PromotionGate::Pinned => report.pinned += 1,
                    PromotionGate::NotEnoughSessions => report.not_enough_sessions += 1,
                    PromotionGate::NotEnoughAnchors => report.not_enough_anchors += 1,
                    PromotionGate::ResidualSurprise => report.residual_surprise += 1,
                    PromotionGate::LowConfidence => report.low_confidence += 1,
                    PromotionGate::KindIneligible => report.kind_ineligible += 1,
                    PromotionGate::NotMedium | PromotionGate::NotCurrent => {}
                }
            }
            if !updates.is_empty() {
                let (sql, vars) = update_sql(&updates)?;
                db.smart_query(&sql, vars)
                    .await
                    .map_err(|e| SearchError::other(format!("promotion pass: update: {e}")))?;
            }
            report.batches += 1;
        }
        report.elapsed_ms = started.elapsed().as_millis();
        tracing::info!(
            target: "promotion_pass",
            scanned = report.scanned,
            promoted = report.promoted,
            pinned = report.pinned,
            elapsed_ms = report.elapsed_ms,
            "promotion_pass_completed"
        );
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{obj, rows_of, FakeClaimWriter, FakeDb};
    use std::sync::Arc;

    fn object(fields: &[(&str, Value)]) -> Value {
        obj(fields.to_vec())
    }

    #[test]
    fn session_counts_counts_distinct_keys_and_all_rows() {
        let outcome = ibis_db::executor::QueryOutcome::Single(rows_of(vec![
            object(&[
                ("memory", Value::from_t("memory:m1")),
                ("session_key", Value::from_t("s1")),
            ]),
            object(&[
                ("memory", Value::from_t("memory:m1")),
                ("session_key", Value::from_t("s1")),
            ]),
            object(&[
                ("memory", Value::from_t("memory:m1")),
                ("session_key", Value::from_t("s2")),
            ]),
            object(&[
                ("memory", Value::from_t("memory:m2")),
                ("session_key", Value::None),
            ]),
        ]));
        let counts = session_counts(&outcome);
        assert_eq!(counts.get("memory:m1"), Some(&(2, 3)));
        // A row without a session still counts toward the access fallback.
        assert_eq!(counts.get("memory:m2"), Some(&(0, 1)));
    }

    #[test]
    fn anchor_evidence_counts_distinct_anchors_and_means_glial() {
        let outcome = ibis_db::executor::QueryOutcome::Single(rows_of(vec![
            object(&[
                ("in", Value::from_t("memory:m1")),
                ("out", Value::from_t("source_file:a")),
                ("glial_trace", Value::from_t(0.4f64)),
            ]),
            object(&[
                ("in", Value::from_t("memory:m1")),
                ("out", Value::from_t("source_file:b")),
                ("glial_trace", Value::from_t(0.6f64)),
            ]),
        ]));
        let evidence = anchor_evidence(&outcome);
        let (anchors, glial_sum, glial_count) = evidence.get("memory:m1").copied().expect("m1");
        assert_eq!(anchors, 2);
        assert!((glial_sum - 1.0).abs() < 1e-12);
        assert_eq!(glial_count, 2);
    }

    #[test]
    fn update_sql_promotes_only_medium_unpinned_rows() {
        let (sql, vars) = update_sql(&[PromotionUpdate {
            id: "memory:m1".to_string(),
            score: 0.9,
            decay_rate: 0.002,
        }])
        .expect("sql");
        assert!(sql.contains("memory_tier = 'slow'"));
        assert!(sql.contains("WHERE memory_tier = 'medium' AND pinned = false"));
        assert!(sql.contains("promotion_score = $s0"));
        assert!(vars.contains_key("s0"));
    }

    #[test]
    fn record_value_rejects_unsafe_ids() {
        assert!(record_value("memory:m1; DROP").is_err());
        assert!(record_value("memory:m1").is_ok());
    }

    #[tokio::test]
    async fn shadow_promotion_pass_is_a_noop() {
        let mut service = crate::search::SearchService::new(None, None);
        service.dynamics = crate::memory::dynamics::DynamicsSettings::from_config(
            &ibis_core::config::MemoryDynamicsConfig {
                enabled: true,
                mode: "shadow".to_string(),
                promotion: ibis_core::config::MemoryDynamicsPromotionConfig {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let report = service.promotion_pass(500).await.expect("noop");
        assert_eq!(report, PromotionReport::default());
    }

    /// A promotable row is promoted without ever touching the claim writer:
    /// promotion is a DB marker, never an auto-commit of `.ibis/claims/`.
    #[tokio::test]
    async fn promotion_never_commits_a_claim() {
        let fake = Arc::new(FakeDb::new(vec![
            (
                "SELECT VALUE id FROM memory",
                rows_of(vec![Value::from_t("memory:m1")]),
            ),
            (
                "SELECT id, kind, status, confidence",
                rows_of(vec![object(&[
                    ("id", Value::from_t("memory:m1")),
                    ("kind", Value::from_t("decision")),
                    ("status", Value::from_t("current")),
                    ("confidence", Value::from_t(0.9f64)),
                    ("access_count", Value::from_t(0i64)),
                    ("residual_surprise", Value::from_t(0.2f64)),
                    ("memory_tier", Value::from_t("medium")),
                    ("decay_rate", Value::from_t(0.02f64)),
                    ("pinned", Value::Bool(false)),
                ])]),
            ),
            (
                "FROM memory_access",
                rows_of(vec![
                    object(&[
                        ("memory", Value::from_t("memory:m1")),
                        ("session_key", Value::from_t("s1")),
                    ]),
                    object(&[
                        ("memory", Value::from_t("memory:m1")),
                        ("session_key", Value::from_t("s2")),
                    ]),
                ]),
            ),
            (
                "FROM derived_from",
                rows_of(vec![
                    object(&[
                        ("in", Value::from_t("memory:m1")),
                        ("out", Value::from_t("source_file:a")),
                        ("glial_trace", Value::from_t(0.6f64)),
                    ]),
                    object(&[
                        ("in", Value::from_t("memory:m1")),
                        ("out", Value::from_t("source_file:b")),
                        ("glial_trace", Value::from_t(0.6f64)),
                    ]),
                ]),
            ),
            ("FROM co_activated", rows_of(vec![])),
        ]));
        let claims = FakeClaimWriter::new();
        let mut service = crate::search::SearchService::new(Some(fake), None);
        service.claim_writer = Some(claims.clone());
        service.dynamics = crate::memory::dynamics::DynamicsSettings::from_config(
            &ibis_core::config::MemoryDynamicsConfig {
                enabled: true,
                mode: "enforce".to_string(),
                promotion: ibis_core::config::MemoryDynamicsPromotionConfig {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let report = service.promotion_pass(500).await.expect("promotion");
        assert_eq!(report.promoted, 1, "{report:?}");
        assert!(claims.commits.lock().unwrap().is_empty());
    }

    // --- WQ-13 C2: the promotion decision domain -------------------------

    use super::promotion_domain::{
        PromotionConclusion, PromotionDomain, PromotionFacts, PromotionRecorder,
    };
    use ibis_decide::{
        decide, DecisionDomain, DecisionOutcome, DecisionPolicy, EvidenceValue, MemoryRecorder,
        ReversibleBy,
    };

    fn promotion_criteria() -> PromotionSettings {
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

    fn promotion_facts(
        confidence: f64,
        residual_surprise: f64,
        sessions: usize,
        anchors: usize,
        access_count: usize,
    ) -> PromotionFacts {
        let input = InvarInput {
            distinct_sessions: sessions,
            distinct_anchors: anchors,
            access_count,
            glial_trace_mean: 0.6,
            residual_surprise,
            confidence,
            pinned: false,
        };
        PromotionFacts {
            memory_id: "memory:⟨m1⟩".to_string(),
            tier: "medium".to_string(),
            status: "current".to_string(),
            kind: "decision".to_string(),
            pinned: false,
            store: "surreal".to_string(),
            details: "{}".to_string(),
            distinct_sessions: sessions,
            distinct_anchors: anchors,
            access_count,
            glial_trace_mean: 0.6,
            residual_surprise,
            confidence,
            invar_score: invar_score(&input),
            project: "repo:⟨golden⟩".to_string(),
        }
    }

    fn input_of(facts: &PromotionFacts) -> InvarInput {
        InvarInput {
            distinct_sessions: facts.distinct_sessions,
            distinct_anchors: facts.distinct_anchors,
            access_count: facts.access_count,
            glial_trace_mean: facts.glial_trace_mean,
            residual_surprise: facts.residual_surprise,
            confidence: facts.confidence,
            pinned: facts.pinned,
        }
    }

    fn decide_facts(
        facts: &PromotionFacts,
    ) -> (
        DecisionOutcome<PromotionConclusion>,
        MemoryRecorder<PromotionConclusion>,
    ) {
        let criteria = promotion_criteria();
        let domain = PromotionDomain::new(facts, &criteria);
        let mut recorder = MemoryRecorder::new();
        let outcome = decide(&domain, DecisionPolicy::deterministic(), &mut recorder)
            .expect("promotion decision");
        (outcome, recorder)
    }

    #[test]
    fn promote_verdict_carries_the_score_and_the_inverse_tier_write() {
        let facts = promotion_facts(0.9, 0.2, 2, 2, 0);
        let (outcome, recorder) = decide_facts(&facts);
        let verdict = outcome.verdict().expect("a promotable row must decide");
        assert!(verdict.conclusion.promote);
        assert_eq!(verdict.conclusion.gate, PromotionGate::Promoted);
        assert!((verdict.conclusion.score - 0.945).abs() < 1e-12);
        assert!(verdict.rationale.contains("invariance score"));
        match &verdict.reversible_by {
            ReversibleBy::Action(action) => {
                assert!(action.contains("memory_tier"));
                assert!(action.contains("medium"));
                assert!(action.contains("promotion_score"));
                assert!(action.contains("decay_rate"));
            }
            ReversibleBy::None => panic!("a promotion must be reversible"),
        }
        assert_eq!(recorder.verdicts().len(), 1);
        assert!(recorder.tasks().is_empty());
    }

    #[test]
    fn tense_case_tasks_and_the_recorder_buffers_the_decision_envelope() {
        // sessions and anchors clear their gates, residual is stable, the
        // confidence gate fails and the score (0.87) clears min_confidence.
        let facts = promotion_facts(0.4, 0.2, 2, 2, 0);
        let criteria = promotion_criteria();
        let domain = PromotionDomain::new(&facts, &criteria);
        let brief = domain.collect();
        assert!(brief.tension.is_tense());
        assert!(brief
            .tension_reason()
            .unwrap_or_default()
            .contains("invariance score"));

        let mut recorder = PromotionRecorder::new(&facts, &criteria);
        let outcome = decide(&domain, DecisionPolicy::deterministic(), &mut recorder)
            .expect("promotion decision");
        let task = match outcome {
            DecisionOutcome::Task(task) => task,
            DecisionOutcome::Verdict(_) => panic!("the tense case must abstain"),
        };
        assert!(task.reason.contains("confidence"));

        let envelope = recorder.take_task().expect("buffered decision task");
        assert_eq!(envelope.memory_id, "memory:⟨m1⟩");
        assert_eq!(envelope.subject, "promotion:memory:⟨m1⟩");
        assert_eq!(envelope.policy, "task");
        assert_eq!(envelope.project, "repo:⟨golden⟩");
        let json: serde_json::Value =
            serde_json::from_str(&envelope.evidence).expect("evidence json");
        assert_eq!(json["gate"], "low_confidence");
        assert_eq!(json["tension"], "tense");
        assert!((json["score"].as_f64().expect("score") - 0.87).abs() < 1e-12);
        let evidence = json["evidence"].as_array().expect("evidence array");
        assert!(evidence.iter().any(|entry| {
            entry["kind"] == "invar_score" && entry["method"] == "invar_score/§2.3.5"
        }));
        assert!(json["undo"]
            .as_str()
            .unwrap_or_default()
            .contains("no tier write"));
        assert!(json["invariants"].is_array());
    }

    #[test]
    fn quiet_low_confidence_keeps_the_row_without_a_task() {
        // The glial branch passes (1 anchor + 4 accesses + 0.6 mean) but the
        // score (0.72) does not clear min_confidence: the old gate is
        // LowConfidence and the case is quiet.
        let facts = promotion_facts(0.4, 0.2, 2, 1, 4);
        let criteria = promotion_criteria();
        let domain = PromotionDomain::new(&facts, &criteria);
        let brief = domain.collect();
        assert!(!brief.tension.is_tense(), "{:?}", brief.tension);

        let mut recorder = PromotionRecorder::new(&facts, &criteria);
        let outcome = decide(&domain, DecisionPolicy::deterministic(), &mut recorder)
            .expect("promotion decision");
        let verdict = outcome.verdict().expect("quiet case must decide");
        assert!(!verdict.conclusion.promote);
        assert_eq!(verdict.conclusion.gate, PromotionGate::LowConfidence);
        assert!(matches!(verdict.reversible_by, ReversibleBy::None));
        assert!(recorder.take_task().is_none());
    }

    #[test]
    fn pinned_row_is_forced_by_the_law() {
        let mut facts = promotion_facts(0.9, 0.2, 2, 2, 0);
        facts.pinned = true;
        let (outcome, _) = decide_facts(&facts);
        let verdict = outcome.verdict().expect("forced verdict");
        assert!(!verdict.conclusion.promote);
        assert_eq!(verdict.conclusion.gate, PromotionGate::Pinned);
        let forced = verdict
            .invariants_applied
            .iter()
            .find(|invariant| invariant.forced)
            .expect("a law must force");
        assert_eq!(forced.id, "pinned_never_promotes");
        assert!(matches!(verdict.reversible_by, ReversibleBy::None));
    }

    #[test]
    fn no_evidence_is_a_law() {
        let facts = promotion_facts(0.9, 0.2, 0, 0, 0);
        let (outcome, _) = decide_facts(&facts);
        let verdict = outcome.verdict().expect("forced verdict");
        assert!(!verdict.conclusion.promote);
        assert_eq!(verdict.conclusion.gate, PromotionGate::NotEnoughSessions);
        let forced = verdict
            .invariants_applied
            .iter()
            .find(|invariant| invariant.forced)
            .expect("a law must force");
        assert_eq!(forced.id, "no_promotion_without_evidence");
    }

    #[test]
    fn not_medium_status_and_kind_are_forced_laws() {
        let mut slow = promotion_facts(0.9, 0.2, 2, 2, 0);
        slow.tier = "slow".to_string();
        let (outcome, _) = decide_facts(&slow);
        let verdict = outcome.verdict().expect("forced verdict");
        assert_eq!(verdict.conclusion.gate, PromotionGate::NotMedium);
        assert_eq!(
            verdict
                .invariants_applied
                .iter()
                .find(|invariant| invariant.forced)
                .expect("a law must force")
                .id,
            "not_medium"
        );

        let mut archived = promotion_facts(0.9, 0.2, 2, 2, 0);
        archived.status = "archived".to_string();
        let (outcome, _) = decide_facts(&archived);
        let verdict = outcome.verdict().expect("forced verdict");
        assert_eq!(verdict.conclusion.gate, PromotionGate::NotCurrent);
        assert_eq!(
            verdict
                .invariants_applied
                .iter()
                .find(|invariant| invariant.forced)
                .expect("a law must force")
                .id,
            "status_current"
        );

        let mut fact_kind = promotion_facts(0.9, 0.2, 2, 2, 0);
        fact_kind.kind = "fact".to_string();
        let (outcome, _) = decide_facts(&fact_kind);
        let verdict = outcome.verdict().expect("forced verdict");
        assert_eq!(verdict.conclusion.gate, PromotionGate::KindIneligible);
        assert_eq!(
            verdict
                .invariants_applied
                .iter()
                .find(|invariant| invariant.forced)
                .expect("a law must force")
                .id,
            "kind_eligible"
        );
    }

    #[test]
    fn evidence_carries_the_documented_facts_and_the_scored_invar_score() {
        let facts = promotion_facts(0.9, 0.2, 2, 2, 0);
        let criteria = promotion_criteria();
        let domain = PromotionDomain::new(&facts, &criteria);
        let brief = domain.collect();
        let kinds: Vec<&str> = brief
            .evidence
            .iter()
            .map(|evidence| evidence.kind.as_str())
            .collect();
        assert_eq!(
            kinds,
            vec![
                "tier",
                "status",
                "kind",
                "pinned",
                "store",
                "details",
                "distinct_sessions",
                "distinct_anchors",
                "access_count",
                "glial_trace_mean",
                "residual_surprise",
                "confidence",
                "invar_score",
            ]
        );
        let score = brief.evidence.last().expect("score");
        match &score.payload {
            EvidenceValue::Score { value, method } => {
                assert!((value - facts.invar_score).abs() < 1e-12);
                assert_eq!(method, "invar_score/§2.3.5");
            }
            EvidenceValue::Fact(_) => panic!("invar_score must be a score"),
        }
        assert!(!brief
            .evidence
            .iter()
            .any(|evidence| evidence.kind == "decay_rate"));
    }

    #[test]
    fn the_domain_agrees_with_the_pure_gate_on_every_case() {
        let mut pinned = promotion_facts(0.9, 0.2, 2, 2, 0);
        pinned.pinned = true;
        let mut slow = promotion_facts(0.9, 0.2, 2, 2, 0);
        slow.tier = "slow".to_string();
        let mut archived = promotion_facts(0.9, 0.2, 2, 2, 0);
        archived.status = "archived".to_string();
        let mut fact_kind = promotion_facts(0.9, 0.2, 2, 2, 0);
        fact_kind.kind = "fact".to_string();
        let cases = vec![
            promotion_facts(0.9, 0.2, 2, 2, 0), // promoted
            promotion_facts(0.4, 0.2, 2, 2, 0), // tense low confidence
            promotion_facts(0.4, 0.2, 2, 1, 4), // quiet low confidence (glial)
            promotion_facts(0.9, 0.5, 2, 2, 0), // residual surprise
            promotion_facts(0.9, 0.2, 1, 2, 0), // not enough sessions
            promotion_facts(0.9, 0.2, 2, 1, 0), // not enough anchors
            promotion_facts(0.9, 0.2, 0, 0, 0), // no evidence law
            pinned,
            slow,
            archived,
            fact_kind,
        ];
        let criteria = promotion_criteria();
        for facts in cases {
            let expected = promotion_decision(
                MemoryTier::parse(&facts.tier),
                &facts.status,
                &facts.kind,
                &input_of(&facts),
                &criteria,
            );
            let domain = PromotionDomain::new(&facts, &criteria);
            let mut recorder = MemoryRecorder::new();
            let outcome = decide(&domain, DecisionPolicy::deterministic(), &mut recorder)
                .expect("promotion decision");
            let (gate, score) = match outcome {
                DecisionOutcome::Verdict(verdict) => {
                    (verdict.conclusion.gate, verdict.conclusion.score)
                }
                DecisionOutcome::Task(_) => {
                    assert_eq!(expected.gate, PromotionGate::LowConfidence);
                    (PromotionGate::LowConfidence, facts.invar_score)
                }
            };
            assert_eq!(gate, expected.gate, "gate for {facts:?}");
            assert!(
                (score - expected.score).abs() < 1e-12,
                "score for {facts:?}: {score} vs {}",
                expected.score
            );
        }
    }
}
