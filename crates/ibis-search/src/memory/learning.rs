//! WQ-13 C3 — learning/priors from resolved decisions (decision-engine §8).
//!
//! The seam is generic: [`LearningEvent`] + [`Priors`] live in `ibis-decide`,
//! the engine never knows this store. This module owns the append-only record
//! (an existing `memory` decision row, `details.scope = "learning:<domain>"`,
//! `details.learning = the event`), the pure fold ([`LearningPriors`]) and the
//! two documented defaults (`PRIOR_BASELINE`, `PRIOR_DELTA`).
//!
//! The rule: a resolved decision that overturns the original conclusion
//! appends one event. For every source in the event, the prior for the
//! original conclusion moves by `-PRIOR_DELTA` and the prior for the resolved
//! conclusion by `+PRIOR_DELTA`, clamped to `[0, 1]`. The original
//! verdict/task/evidence row is never updated; the event is a new fact, and
//! an undo appends an inverse reversal record, never a delete.
//!
//! No schema change: the record reuses `memory` (`kind = 'decision'`), the
//! `details` FLEXIBLE object and the existing indexes. The deterministic id
//! makes a retry idempotent and a second decision a second row.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value as JsonValue};
use sha2::{Digest, Sha256};

use ibis_db::executor::{Executor, Vars};
use ibis_db::ids::{format_record_id, is_safe_record_id};
use ibis_db::value::Value;
use ibis_decide::{Evidence, LearningEvent, ObservedAt, Priors};

use super::details::json_to_surreal_value;
use super::TABLE_MEMORY;
use crate::rows;

/// The `details.scope` prefix of a learning record.
pub const LEARNING_SCOPE_PREFIX: &str = "learning:";
/// The prior a source starts with for a conclusion in a domain.
pub const PRIOR_BASELINE: f64 = 0.5;
/// The documented default move of one overturned decision.
pub const PRIOR_DELTA: f64 = 0.05;
/// The record version written into `details.record_version`.
pub const LEARNING_RECORD_VERSION: &str = "wq13-c3.1";
/// The learning domain of the C4 conflict resolution.
pub const CONFLICT_LEARNING_DOMAIN: &str = "conflict";
/// The learning domain of the C5 continuation resolution.
pub const IDENTITY_LEARNING_DOMAIN: &str = "identity";
/// The deterministic conclusion the identity domain's judgement reaches on a
/// tense brief. A C5 `continued`/`forked` resolution overturns it.
pub const DETERMINISTIC_TENSE_CONCLUSION: &str = "ambiguous";
/// The provenance label of the C5 auto judge.
const JUDGE_SOURCE_PREFIX: &str = "judge:";
/// The provenance label of a human/CLI resolution.
const HUMAN_SOURCE_PREFIX: &str = "human:";

/// One (source, conclusion) weight move recorded by an event (or its
/// reversal). The fold sums these; it never re-derives a delta from a changed
/// constant.
#[derive(Debug, Clone, PartialEq)]
pub struct PriorDelta {
    pub source: String,
    pub conclusion: String,
    pub delta: f64,
}

/// The append-only reversal fact of an undone resolution. It never replaces
/// the original event; it carries the inverse deltas.
#[derive(Debug, Clone, PartialEq)]
pub struct LearningReversal {
    /// The decision whose event is reversed.
    pub of: String,
    pub domain: String,
    pub reason: String,
    pub actor: String,
    pub at: ObservedAt,
}

/// One decoded learning record: exactly one of the event / the reversal, plus
/// the recorded deltas.
#[derive(Debug, Clone, PartialEq)]
pub struct LearningRecord {
    pub event: Option<LearningEvent>,
    pub reversal: Option<LearningReversal>,
    pub prior_delta: Vec<PriorDelta>,
}

impl LearningRecord {
    /// The domain of the record (event or reversal).
    pub fn domain(&self) -> &str {
        match (&self.event, &self.reversal) {
            (Some(event), _) => &event.domain,
            (_, Some(reversal)) => &reversal.domain,
            _ => "",
        }
    }

    /// Decodes `memory.details`. A record has exactly one of `learning` (the
    /// event) and `learning_reversal`; `prior_delta` is required.
    ///
    /// The JSON entry point converts to the store value first: the delta is a
    /// fractional float and the store `Value` keeps it exact (`rows::
    /// numeric_float`), while a lossy int-preferring JSON projection would
    /// truncate `-0.05` to `0`. The store reader uses [`Self::from_details_value`]
    /// directly.
    pub fn from_details(details: &JsonValue) -> Result<Self, String> {
        let value = json_to_surreal_value(details)
            .ok_or_else(|| "learning details are not a JSON object".to_string())?;
        Self::from_details_value(&value)
    }

    /// Decodes the store `details` object without a lossy JSON projection.
    pub fn from_details_value(value: &Value) -> Result<Self, String> {
        let Value::Object(details) = value else {
            return Err("learning details are not an object".to_string());
        };
        let scope = rows::scalar_string(rows::field(details, "scope"));
        if !scope.starts_with(LEARNING_SCOPE_PREFIX) {
            return Err(format!(
                "not a learning record: details.scope {scope:?} does not start with \
                 {LEARNING_SCOPE_PREFIX:?}"
            ));
        }
        let event = match rows::field(details, "learning") {
            Value::Object(_) => Some(event_from_value(rows::field(details, "learning"))?),
            Value::None | Value::Null => None,
            other => {
                return Err(format!(
                    "learning record `learning` is not an object: {other:?}"
                ))
            }
        };
        let reversal = match rows::field(details, "learning_reversal") {
            Value::Object(_) => Some(reversal_from_value(rows::field(
                details,
                "learning_reversal",
            ))?),
            Value::None | Value::Null => None,
            other => {
                return Err(format!(
                    "learning record `learning_reversal` is not an object: {other:?}"
                ))
            }
        };
        if event.is_some() == reversal.is_some() {
            return Err(
                "a learning record carries exactly one of `learning` and `learning_reversal`"
                    .to_string(),
            );
        }
        let prior_delta = match rows::field(details, "prior_delta") {
            Value::Array(items) => items
                .iter()
                .map(delta_from_value)
                .collect::<Result<Vec<_>, _>>()?,
            Value::None | Value::Null => Vec::new(),
            other => {
                return Err(format!(
                    "learning record `prior_delta` is not an array: {other:?}"
                ))
            }
        };
        Ok(Self {
            event,
            reversal,
            prior_delta,
        })
    }
}

/// The result of one append: the record id, whether it was created, and the
/// decoded record (the replay returns the stored one).
#[derive(Debug, Clone, PartialEq)]
pub struct LearningAppend {
    pub memory: String,
    pub created: bool,
    pub record: LearningRecord,
}

/// The in-memory priors fold. The engine's [`Priors`] implementation; the
/// async store rehydrates it from the append-only records.
#[derive(Debug, Clone, Default)]
pub struct LearningPriors {
    deltas: BTreeMap<(String, String, String), f64>,
}

impl LearningPriors {
    pub fn new() -> Self {
        Self::default()
    }

    /// Folds every record (events and reversals) in order. The sum is
    /// commutative, so the order only affects the audit trail, not the value.
    pub fn from_records<'a>(records: impl IntoIterator<Item = &'a LearningRecord>) -> Self {
        let mut priors = Self::new();
        for record in records {
            priors.apply_record(record);
        }
        priors
    }

    /// Folds the recorded deltas of one record.
    pub fn apply_record(&mut self, record: &LearningRecord) {
        let domain = record.domain().to_string();
        for delta in &record.prior_delta {
            self.apply(&domain, delta);
        }
    }

    fn apply(&mut self, domain: &str, delta: &PriorDelta) {
        if delta.source.trim().is_empty()
            || delta.conclusion.trim().is_empty()
            || !delta.delta.is_finite()
        {
            return;
        }
        *self
            .deltas
            .entry((
                domain.to_string(),
                delta.source.clone(),
                delta.conclusion.clone(),
            ))
            .or_insert(0.0) += delta.delta;
    }
}

impl Priors for LearningPriors {
    fn prior(&self, domain: &str, source: &str, conclusion: &str) -> f64 {
        let key = (
            domain.to_string(),
            source.to_string(),
            conclusion.to_string(),
        );
        clamp_prior(PRIOR_BASELINE + self.deltas.get(&key).copied().unwrap_or(0.0))
    }

    fn learn(&mut self, event: &LearningEvent) {
        for delta in event_deltas(event) {
            self.apply(&event.domain, &delta);
        }
    }
}

/// `0.5 + Σ delta`, clamped to `[0, 1]`. A non-finite sum falls back to the
/// baseline instead of poisoning the fold.
pub fn clamp_prior(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        PRIOR_BASELINE
    }
}

/// The deltas one event records: for every distinct source, the original
/// conclusion loses `PRIOR_DELTA` and the resolved conclusion gains it.
pub fn event_deltas(event: &LearningEvent) -> Vec<PriorDelta> {
    if event.original_conclusion.trim() == event.resolved_conclusion.trim() {
        return Vec::new();
    }
    let mut seen = BTreeSet::new();
    let mut deltas = Vec::new();
    for source in &event.sources {
        let source = source.trim();
        if source.is_empty() || !seen.insert(source.to_string()) {
            continue;
        }
        deltas.push(PriorDelta {
            source: source.to_string(),
            conclusion: event.original_conclusion.clone(),
            delta: -PRIOR_DELTA,
        });
        deltas.push(PriorDelta {
            source: source.to_string(),
            conclusion: event.resolved_conclusion.clone(),
            delta: PRIOR_DELTA,
        });
    }
    deltas
}

/// `sha256:<hex>` of the canonical evidence JSON with the appended
/// `resolution` removed. The original detection/brief evidence is therefore
/// digestible before and after the resolution: the C4/C5 contract appends the
/// resolution key, it never rewrites the original fields.
pub fn evidence_digest(evidence: &JsonValue) -> String {
    let mut canonical = evidence.clone();
    if let Some(object) = canonical.as_object_mut() {
        object.remove("resolution");
    }
    let text = serde_json::to_string(&canonical).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("sha256:{hex}")
}

/// The C4 learning event: the detector's proposed winner vs the resolved
/// claim. `None` when the resolution accepts the proposal (there is no
/// overturn) or the values are empty.
#[allow(clippy::too_many_arguments)]
pub fn conflict_learning_event(
    decision_id: &str,
    subject: &str,
    original_conclusion: &str,
    resolved_conclusion: &str,
    evidence: &JsonValue,
    actor: &str,
    reason: &str,
    resolved_at: ObservedAt,
) -> Option<LearningEvent> {
    if original_conclusion.trim().is_empty()
        || resolved_conclusion.trim().is_empty()
        || original_conclusion.trim() == resolved_conclusion.trim()
    {
        return None;
    }
    let authorities: BTreeSet<&str> = evidence
        .get("authorities")
        .and_then(JsonValue::as_array)
        .map(|items| items.iter().filter_map(JsonValue::as_str).collect())
        .unwrap_or_default();
    let mut sources = Vec::new();
    if let Some(claims) = evidence.get("claims").and_then(JsonValue::as_array) {
        for claim in claims {
            let owner = claim
                .get("owner_repo")
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            if !owner.is_empty() && authorities.contains(owner) {
                push_unique(&mut sources, &format!("scope_authority:{owner}"));
            }
        }
    }
    push_unique(&mut sources, &format!("{HUMAN_SOURCE_PREFIX}{actor}"));
    Some(LearningEvent {
        decision_id: decision_id.trim().to_string(),
        domain: CONFLICT_LEARNING_DOMAIN.to_string(),
        subject: subject.trim().to_string(),
        original_conclusion: original_conclusion.trim().to_string(),
        resolved_conclusion: resolved_conclusion.trim().to_string(),
        sources,
        evidence_digest: evidence_digest(evidence),
        reason: reason.trim().to_string(),
        resolved_at,
    })
}

/// The C5 learning event: the deterministic `ambiguous` judgement vs the
/// `continued`/`forked` resolution. The resolution source is the judge when
/// the resolution carries the auto judge record (`extra`), otherwise the
/// actor (the CLI path).
#[allow(clippy::too_many_arguments)]
pub fn identity_learning_event(
    decision_id: &str,
    subject: &str,
    resolved_conclusion: &str,
    evidence: &JsonValue,
    extra: Option<&JsonValue>,
    actor: &str,
    reason: &str,
    resolved_at: ObservedAt,
) -> Option<LearningEvent> {
    if resolved_conclusion != "continued" && resolved_conclusion != "forked" {
        return None;
    }
    let mut sources = Vec::new();
    if let Some(items) = evidence.get("evidence").and_then(JsonValue::as_array) {
        for item in items {
            if let Some(source) = item.get("source").and_then(JsonValue::as_str) {
                push_unique(&mut sources, source);
            }
        }
    }
    let provider = extra
        .and_then(|value| value.get("judge"))
        .and_then(|value| value.get("provider"))
        .and_then(JsonValue::as_str);
    let resolution_source = match provider {
        Some(provider) if !provider.trim().is_empty() => {
            format!("{JUDGE_SOURCE_PREFIX}{}", provider.trim())
        }
        _ => format!("{HUMAN_SOURCE_PREFIX}{}", actor.trim()),
    };
    push_unique(&mut sources, &resolution_source);
    Some(LearningEvent {
        decision_id: decision_id.trim().to_string(),
        domain: IDENTITY_LEARNING_DOMAIN.to_string(),
        subject: subject.trim().to_string(),
        original_conclusion: DETERMINISTIC_TENSE_CONCLUSION.to_string(),
        resolved_conclusion: resolved_conclusion.trim().to_string(),
        sources,
        evidence_digest: evidence_digest(evidence),
        reason: reason.trim().to_string(),
        resolved_at,
    })
}

fn push_unique(values: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if !value.is_empty() && !values.iter().any(|existing| existing == value) {
        values.push(value.to_string());
    }
}

// ─────────────────────────────────────────────────────────────────────────
// The store adapter (append-only; no schema change)
// ─────────────────────────────────────────────────────────────────────────

/// Appends one learning event as a `memory` decision record.
///
/// Idempotent by the deterministic decision key: a retry returns the stored
/// record with `created = false`. The write is `CREATE`, never `UPSERT`; an
/// existing row is never overwritten.
pub async fn append_learning_event(
    db: &dyn Executor,
    event: &LearningEvent,
) -> Result<LearningAppend, String> {
    validate_event(event)?;
    let memory_id = learning_memory_id(&event.decision_id)?;
    if let Some(record) = read_learning_record(db, &memory_id).await? {
        return Ok(LearningAppend {
            memory: memory_id,
            created: false,
            record,
        });
    }
    let record = LearningRecord {
        event: Some(event.clone()),
        reversal: None,
        prior_delta: event_deltas(event),
    };
    match create_event_record(db, &memory_id, &record, event).await {
        Ok(()) => Ok(LearningAppend {
            memory: memory_id,
            created: true,
            record,
        }),
        Err(error) => {
            if let Some(record) = read_learning_record(db, &memory_id).await? {
                return Ok(LearningAppend {
                    memory: memory_id,
                    created: false,
                    record,
                });
            }
            Err(error)
        }
    }
}

/// Appends the inverse reversal record of an undone resolution. The original
/// event stays; the fold nets the priors back to the pre-event value.
///
/// `None` when the decision appended no learning event (an accepted proposal,
/// a keep-both or an ambiguous continuation) or the decision is already a
/// reversal.
pub async fn append_learning_reversal(
    db: &dyn Executor,
    decision_id: &str,
    reason: &str,
    actor: &str,
    at: ObservedAt,
) -> Result<Option<LearningAppend>, String> {
    let original_id = learning_memory_id(decision_id)?;
    let Some(original) = read_learning_record(db, &original_id).await? else {
        return Ok(None);
    };
    let Some(event) = original.event.as_ref() else {
        return Ok(None);
    };
    let reversal_id = reversal_memory_id(decision_id)?;
    if let Some(record) = read_learning_record(db, &reversal_id).await? {
        return Ok(Some(LearningAppend {
            memory: reversal_id,
            created: false,
            record,
        }));
    }
    let prior_delta = original
        .prior_delta
        .iter()
        .map(|delta| PriorDelta {
            source: delta.source.clone(),
            conclusion: delta.conclusion.clone(),
            delta: -delta.delta,
        })
        .collect();
    let reversal = LearningReversal {
        of: decision_id.trim().to_string(),
        domain: event.domain.clone(),
        reason: reason.trim().to_string(),
        actor: actor.trim().to_string(),
        at,
    };
    let record = LearningRecord {
        event: None,
        reversal: Some(reversal.clone()),
        prior_delta,
    };
    match create_reversal_record(db, &reversal_id, &record, &reversal).await {
        Ok(()) => Ok(Some(LearningAppend {
            memory: reversal_id,
            created: true,
            record,
        })),
        Err(error) => {
            if let Some(record) = read_learning_record(db, &reversal_id).await? {
                return Ok(Some(LearningAppend {
                    memory: reversal_id,
                    created: false,
                    record,
                }));
            }
            Err(error)
        }
    }
}

/// Loads every current learning record of a domain (events and reversals), in
/// creation order.
pub async fn read_learning_records(
    db: &dyn Executor,
    domain: &str,
) -> Result<Vec<LearningRecord>, String> {
    let domain = domain.trim();
    if domain.is_empty() {
        return Err("a learning domain must not be empty".to_string());
    }
    let mut vars = Vars::new();
    vars.insert(
        "scope".into(),
        Value::from_t(format!("{LEARNING_SCOPE_PREFIX}{domain}")),
    );
    let outcome = db
        .smart_query(
            "SELECT details FROM memory WHERE details.scope = $scope AND status = 'current' \
             ORDER BY created_at ASC, id ASC;",
            vars,
        )
        .await
        .map_err(|error| format!("read learning records for {domain:?}: {error}"))?;
    let mut records = Vec::new();
    for row in rows::object_rows(&rows::normalize_rows(&outcome).unwrap_or_default()) {
        records.push(LearningRecord::from_details_value(rows::field(
            row, "details",
        ))?);
    }
    Ok(records)
}

/// The folded prior of one `(domain, source, conclusion)` triple.
pub async fn prior(
    db: &dyn Executor,
    domain: &str,
    source: &str,
    conclusion: &str,
) -> Result<f64, String> {
    let records = read_learning_records(db, domain).await?;
    let priors = LearningPriors::from_records(records.iter());
    Ok(priors.prior(domain, source, conclusion))
}

/// The prior as evidence for the next similar case: a score with its method
/// and provenance, ready to be included in a brief.
pub async fn prior_evidence(
    db: &dyn Executor,
    domain: &str,
    source: &str,
    conclusion: &str,
    observed_at: ObservedAt,
) -> Result<Evidence, String> {
    let value = prior(db, domain, source, conclusion).await?;
    Ok(Evidence::score(
        format!("prior:{source}:{conclusion}"),
        "decision_learning",
        observed_at,
        value,
        "decision_learning/§8",
    ))
}

/// The deterministic memory id of a decision's learning event.
pub fn learning_memory_id(decision_id: &str) -> Result<String, String> {
    let key = decision_key(decision_id)?;
    record_id(&format!("decision_learning_{key}"))
}

/// The deterministic memory id of a decision's learning reversal.
pub fn reversal_memory_id(decision_id: &str) -> Result<String, String> {
    let key = decision_key(decision_id)?;
    record_id(&format!("decision_learning_reversal_{key}"))
}

fn record_id(key: &str) -> Result<String, String> {
    let id = format_record_id(TABLE_MEMORY, key);
    if !is_safe_record_id(&id) {
        return Err(format!("invalid learning memory id {id:?}"));
    }
    Ok(id)
}

/// The bare key of a decision id: `task:<ulid>` / `memory:<ulid>` / a bare
/// key. Only `[A-Za-z0-9_-]` is accepted, so the deterministic memory id is
/// always a safe record id.
fn decision_key(decision_id: &str) -> Result<String, String> {
    let trimmed = decision_id.trim();
    if trimmed.is_empty() {
        return Err("a learning event needs a decision id".to_string());
    }
    let key = trimmed
        .split_once(':')
        .map(|(_, key)| key)
        .unwrap_or(trimmed);
    let key = key
        .trim_matches(|c| c == '\u{27e8}' || c == '\u{27e9}' || c == '?' || c == '`' || c == '"');
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!("invalid decision id {decision_id:?}"));
    }
    Ok(key.to_string())
}

fn validate_event(event: &LearningEvent) -> Result<(), String> {
    if event.decision_id.trim().is_empty() {
        return Err("a learning event needs a decision id".to_string());
    }
    if event.domain.trim().is_empty() {
        return Err("a learning event needs a domain".to_string());
    }
    if event.original_conclusion.trim().is_empty() || event.resolved_conclusion.trim().is_empty() {
        return Err("a learning event needs both conclusions".to_string());
    }
    if event.original_conclusion.trim() == event.resolved_conclusion.trim() {
        return Err("a learning event must record an overturn (original == resolved)".to_string());
    }
    if event.sources.is_empty() {
        return Err("a learning event needs at least one source".to_string());
    }
    if event.evidence_digest.trim().is_empty() {
        return Err("a learning event needs an evidence digest".to_string());
    }
    if event.reason.trim().is_empty() {
        return Err("a learning event needs a reason".to_string());
    }
    Ok(())
}

async fn read_learning_record(
    db: &dyn Executor,
    memory_id: &str,
) -> Result<Option<LearningRecord>, String> {
    let outcome = db
        .smart_query(
            &format!("SELECT details FROM {memory_id} LIMIT 1;"),
            Vars::new(),
        )
        .await
        .map_err(|error| format!("read learning record {memory_id}: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    let Some(row) = rows::object_rows(&rows).into_iter().next() else {
        return Ok(None);
    };
    LearningRecord::from_details_value(rows::field(row, "details")).map(Some)
}

async fn create_event_record(
    db: &dyn Executor,
    memory_id: &str,
    record: &LearningRecord,
    event: &LearningEvent,
) -> Result<(), String> {
    let details = json!({
        "scope": format!("{LEARNING_SCOPE_PREFIX}{}", event.domain),
        "learning": event_to_json(event),
        "prior_delta": deltas_to_json(&record.prior_delta),
        "record_version": LEARNING_RECORD_VERSION,
    });
    let title = format!(
        "decision learning: {} {} -> {}",
        event.domain, event.original_conclusion, event.resolved_conclusion
    );
    let content = format!(
        "Decision learning for domain `{}`, decision `{}`, subject `{}`: the original conclusion \
         `{}` was overturned to `{}`. Reason: {}. Sources: {}. Evidence digest: {}. The original \
         verdict/evidence row is unchanged; this record is an appended fact and only moves the \
         priors by ±{} (clamped to [0,1]).",
        event.domain,
        event.decision_id,
        event.subject,
        event.original_conclusion,
        event.resolved_conclusion,
        event.reason,
        event.sources.join(", "),
        event.evidence_digest,
        PRIOR_DELTA
    );
    insert_record(
        db,
        memory_id,
        &title,
        &content,
        &details,
        &["decision-learning"],
    )
    .await
}

async fn create_reversal_record(
    db: &dyn Executor,
    memory_id: &str,
    record: &LearningRecord,
    reversal: &LearningReversal,
) -> Result<(), String> {
    let details = json!({
        "scope": format!("{LEARNING_SCOPE_PREFIX}{}", reversal.domain),
        "learning_reversal": {
            "of": reversal.of,
            "domain": reversal.domain,
            "reason": reversal.reason,
            "actor": reversal.actor,
            "at": reversal.at,
        },
        "prior_delta": deltas_to_json(&record.prior_delta),
        "record_version": LEARNING_RECORD_VERSION,
    });
    let title = format!(
        "decision learning reversal: {} {}",
        reversal.domain, reversal.of
    );
    let content = format!(
        "The learning event of decision `{}` in domain `{}` is reversed: the resolution was \
         undone. Reason: {}. Recorded by {}. The original learning event is preserved; this \
         reversal appends the inverse prior deltas, so the fold returns to the pre-event \
         weights.",
        reversal.of, reversal.domain, reversal.reason, reversal.actor
    );
    insert_record(
        db,
        memory_id,
        &title,
        &content,
        &details,
        &["decision-learning", "decision-learning-reversal"],
    )
    .await
}

async fn insert_record(
    db: &dyn Executor,
    memory_id: &str,
    title: &str,
    content: &str,
    details: &JsonValue,
    extra_tags: &[&str],
) -> Result<(), String> {
    let details = json_to_surreal_value(details)
        .ok_or_else(|| format!("learning record {memory_id}: details are not a JSON object"))?;
    let mut tags = vec!["decision-learning".to_string()];
    for tag in extra_tags {
        if !tags.iter().any(|existing| existing == tag) {
            tags.push((*tag).to_string());
        }
    }
    let mut vars = Vars::new();
    vars.insert("title".into(), Value::from_t(title));
    vars.insert("content".into(), Value::from_t(content));
    vars.insert("tags".into(), Value::from_t(tags));
    vars.insert("details".into(), details);
    db.smart_query(
        &format!(
            "CREATE {memory_id} SET kind = 'decision', title = $title, content = $content, \
             status = 'current', confidence = 1.0, visibility = 'team', owner = \
             'decision_learning', tags = $tags, details = $details, created_at = time::now(), \
             updated_at = time::now(), memory_tier = 'medium', residual_surprise = 1.0, \
             momentum_acc = 0.0, relevance_weight = 1.0, decay_rate = 0.02, access_count = 0, \
             pinned = false;"
        ),
        vars,
    )
    .await
    .map(|_| ())
    .map_err(|error| format!("create learning record {memory_id}: {error}"))
}

fn event_to_json(event: &LearningEvent) -> JsonValue {
    json!({
        "decision_id": event.decision_id,
        "domain": event.domain,
        "subject": event.subject,
        "original_conclusion": event.original_conclusion,
        "resolved_conclusion": event.resolved_conclusion,
        "sources": event.sources,
        "evidence_digest": event.evidence_digest,
        "reason": event.reason,
        "resolved_at": event.resolved_at,
    })
}

fn event_from_value(value: &Value) -> Result<LearningEvent, String> {
    let Value::Object(object) = value else {
        return Err("learning event is not an object".to_string());
    };
    let string = |key: &str| -> Result<String, String> {
        let value = rows::scalar_string(rows::field(object, key));
        if value.trim().is_empty() {
            return Err(format!("learning event has no `{key}`"));
        }
        Ok(value)
    };
    Ok(LearningEvent {
        decision_id: string("decision_id")?,
        domain: string("domain")?,
        subject: string("subject")?,
        original_conclusion: string("original_conclusion")?,
        resolved_conclusion: string("resolved_conclusion")?,
        sources: rows::string_slice(rows::field(object, "sources")),
        evidence_digest: string("evidence_digest")?,
        reason: string("reason")?,
        resolved_at: rows::numeric_float(rows::field(object, "resolved_at")) as u64,
    })
}

fn reversal_from_value(value: &Value) -> Result<LearningReversal, String> {
    let Value::Object(object) = value else {
        return Err("learning reversal is not an object".to_string());
    };
    let string = |key: &str| -> Result<String, String> {
        let value = rows::scalar_string(rows::field(object, key));
        if value.trim().is_empty() {
            return Err(format!("learning reversal has no `{key}`"));
        }
        Ok(value)
    };
    Ok(LearningReversal {
        of: string("of")?,
        domain: string("domain")?,
        reason: string("reason")?,
        actor: string("actor")?,
        at: rows::numeric_float(rows::field(object, "at")) as u64,
    })
}

fn delta_from_value(value: &Value) -> Result<PriorDelta, String> {
    let Value::Object(object) = value else {
        return Err("prior delta is not an object".to_string());
    };
    let string = |key: &str| -> Result<String, String> {
        let value = rows::scalar_string(rows::field(object, key));
        if value.trim().is_empty() {
            return Err(format!("prior delta has no `{key}`"));
        }
        Ok(value)
    };
    Ok(PriorDelta {
        source: string("source")?,
        conclusion: string("conclusion")?,
        delta: rows::numeric_float(rows::field(object, "delta")),
    })
}

fn deltas_to_json(deltas: &[PriorDelta]) -> Vec<JsonValue> {
    deltas
        .iter()
        .map(|delta| {
            json!({
                "source": delta.source,
                "conclusion": delta.conclusion,
                "delta": delta.delta,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(original: &str, resolved: &str) -> LearningEvent {
        LearningEvent {
            decision_id: "task:01arz3ndektsv4rrffq69g5fav".to_string(),
            domain: CONFLICT_LEARNING_DOMAIN.to_string(),
            subject: "conflict:scope:key".to_string(),
            original_conclusion: original.to_string(),
            resolved_conclusion: resolved.to_string(),
            sources: vec![
                "scope_authority:repo:a".to_string(),
                "human:tester".to_string(),
            ],
            evidence_digest: "sha256:abc".to_string(),
            reason: "the member claim is the local truth".to_string(),
            resolved_at: 1_700_000_000_000,
        }
    }

    #[test]
    fn deltas_are_symmetric_deduped_and_skip_a_non_overturn() {
        let event = event("claim:a", "claim:b");
        let deltas = event_deltas(&event);
        assert_eq!(deltas.len(), 4);
        assert_eq!(deltas[0].delta, -PRIOR_DELTA);
        assert_eq!(deltas[0].conclusion, "claim:a");
        assert_eq!(deltas[1].delta, PRIOR_DELTA);
        assert_eq!(deltas[1].conclusion, "claim:b");

        let mut duplicate = event.clone();
        duplicate.sources.push("human:tester".to_string());
        assert_eq!(event_deltas(&duplicate).len(), 4, "sources are deduped");

        let mut same = event.clone();
        same.resolved_conclusion = same.original_conclusion.clone();
        assert!(event_deltas(&same).is_empty());
    }

    #[test]
    fn fold_clamps_to_the_unit_interval() {
        let event = event("claim:a", "claim:b");
        let mut priors = LearningPriors::new();
        assert_eq!(
            priors.prior(CONFLICT_LEARNING_DOMAIN, "human:tester", "claim:a"),
            PRIOR_BASELINE
        );
        priors.learn(&event);
        assert!(
            (priors.prior(CONFLICT_LEARNING_DOMAIN, "human:tester", "claim:a") - 0.45).abs() < 1e-9
        );
        assert!(
            (priors.prior(CONFLICT_LEARNING_DOMAIN, "human:tester", "claim:b") - 0.55).abs() < 1e-9
        );
        for _ in 0..20 {
            priors.learn(&event);
        }
        assert_eq!(
            priors.prior(CONFLICT_LEARNING_DOMAIN, "human:tester", "claim:a"),
            0.0
        );
        assert_eq!(
            priors.prior(CONFLICT_LEARNING_DOMAIN, "human:tester", "claim:b"),
            1.0
        );
        assert_eq!(clamp_prior(f64::NAN), PRIOR_BASELINE);
    }

    #[test]
    fn reversal_nets_the_fold_back_to_the_baseline() {
        let event = event("claim:a", "claim:b");
        let record = LearningRecord {
            event: Some(event.clone()),
            reversal: None,
            prior_delta: event_deltas(&event),
        };
        let inverse = LearningRecord {
            event: None,
            reversal: Some(LearningReversal {
                of: event.decision_id.clone(),
                domain: event.domain.clone(),
                reason: "wrong call".to_string(),
                actor: "tester".to_string(),
                at: 1_700_000_001_000,
            }),
            prior_delta: record
                .prior_delta
                .iter()
                .map(|delta| PriorDelta {
                    source: delta.source.clone(),
                    conclusion: delta.conclusion.clone(),
                    delta: -delta.delta,
                })
                .collect(),
        };
        let priors = LearningPriors::from_records([&record, &inverse]);
        assert!(
            (priors.prior(CONFLICT_LEARNING_DOMAIN, "human:tester", "claim:a") - 0.5).abs() < 1e-9
        );
        assert!(
            (priors.prior(CONFLICT_LEARNING_DOMAIN, "human:tester", "claim:b") - 0.5).abs() < 1e-9
        );
    }

    #[test]
    fn record_round_trips_the_event_and_the_delta() {
        let event = event("claim:a", "claim:b");
        let record = LearningRecord {
            event: Some(event.clone()),
            reversal: None,
            prior_delta: event_deltas(&event),
        };
        let details = json!({
            "scope": "learning:conflict",
            "learning": event_to_json(&event),
            "prior_delta": deltas_to_json(&record.prior_delta),
            "record_version": LEARNING_RECORD_VERSION,
        });
        let decoded = LearningRecord::from_details(&details).expect("decode");
        assert_eq!(decoded, record);
        assert_eq!(decoded.domain(), CONFLICT_LEARNING_DOMAIN);
        let priors = LearningPriors::from_records([&decoded]);
        assert!(
            (priors.prior(
                CONFLICT_LEARNING_DOMAIN,
                "scope_authority:repo:a",
                "claim:a"
            ) - 0.45)
                .abs()
                < 1e-9
        );
        assert!(
            (priors.prior(
                CONFLICT_LEARNING_DOMAIN,
                "scope_authority:repo:a",
                "claim:b"
            ) - 0.55)
                .abs()
                < 1e-9
        );
        assert!(LearningRecord::from_details(&json!({"scope": "other"})).is_err());
        assert!(LearningRecord::from_details(&json!({
            "scope": "learning:conflict",
            "learning": event_to_json(&event),
            "learning_reversal": {"of": "x", "domain": "conflict", "reason": "r", "actor": "a", "at": 1},
        }))
        .is_err());
    }

    #[test]
    fn deterministic_ids_are_safe_and_stable() {
        let decision = "task:01arz3ndektsv4rrffq69g5fav";
        let id = learning_memory_id(decision).expect("id");
        assert_eq!(
            id,
            "memory:\u{27e8}decision_learning_01arz3ndektsv4rrffq69g5fav\u{27e9}"
        );
        assert!(is_safe_record_id(&id));
        assert_eq!(learning_memory_id(decision).unwrap(), id);
        assert_eq!(
            reversal_memory_id(decision).unwrap(),
            "memory:\u{27e8}decision_learning_reversal_01arz3ndektsv4rrffq69g5fav\u{27e9}"
        );
        assert_eq!(
            learning_memory_id("task:\u{27e8}01arz3ndektsv4rrffq69g5fav\u{27e9}").unwrap(),
            id
        );
        assert!(learning_memory_id("task:../etc/passwd").is_err());
        assert!(learning_memory_id("").is_err());
    }

    #[test]
    fn digest_ignores_the_appended_resolution() {
        let before = json!({"scope": "scope:one", "key": "use postgres", "claims": [{"memory_id": "memory:a"}]});
        let mut after = before.clone();
        after["resolution"] = json!({"outcome": "memory:a", "reason": "authority"});
        assert_eq!(evidence_digest(&before), evidence_digest(&after));
        assert!(evidence_digest(&before).starts_with("sha256:"));
        let mut changed = before.clone();
        changed["key"] = json!("use mysql");
        assert_ne!(evidence_digest(&before), evidence_digest(&changed));
    }

    #[test]
    fn constructors_only_fire_on_an_overturn() {
        let evidence = json!({
            "scope": "scope:one",
            "key": "use postgres",
            "authorities": ["repo:a"],
            "claims": [
                {"memory_id": "memory:a", "owner_repo": "repo:a"},
                {"memory_id": "memory:b", "owner_repo": "repo:b"},
            ],
        });
        let accepted = conflict_learning_event(
            "task:t1",
            "conflict:scope:one:use postgres",
            "memory:a",
            "memory:a",
            &evidence,
            "tester",
            "accept",
            1,
        );
        assert!(
            accepted.is_none(),
            "an accepted proposal is not an overturn"
        );
        let overturn = conflict_learning_event(
            "task:t1",
            "conflict:scope:one:use postgres",
            "memory:a",
            "memory:b",
            &evidence,
            "tester",
            "override",
            1,
        )
        .expect("overturn");
        assert_eq!(
            overturn.sources,
            vec![
                "scope_authority:repo:a".to_string(),
                "human:tester".to_string()
            ]
        );
        assert_eq!(overturn.original_conclusion, "memory:a");
        assert_eq!(overturn.resolved_conclusion, "memory:b");

        let brief = json!({
            "subject": "github.com/acme/ibis",
            "evidence": [
                {"source": "sighting", "fact": "x"},
                {"source": "config", "fact": "y"},
            ],
        });
        assert!(identity_learning_event(
            "task:t2",
            "github.com/acme/ibis",
            "ambiguous",
            &brief,
            None,
            "identity_resolve",
            "no decision",
            1,
        )
        .is_none());
        let cli = identity_learning_event(
            "task:t2",
            "github.com/acme/ibis",
            "continued",
            &brief,
            None,
            "identity_resolve",
            "moved",
            1,
        )
        .expect("cli resolution");
        assert!(cli.sources.contains(&"human:identity_resolve".to_string()));
        assert_eq!(cli.original_conclusion, DETERMINISTIC_TENSE_CONCLUSION);
        let auto_extra = json!({"judge": {"provider": "fake-judge"}});
        let auto = identity_learning_event(
            "task:t3",
            "github.com/acme/ibis",
            "forked",
            &brief,
            Some(&auto_extra),
            "repo_identity_auto",
            "diverged",
            1,
        )
        .expect("auto resolution");
        assert!(auto.sources.contains(&"judge:fake-judge".to_string()));
        assert!(auto.sources.contains(&"sighting".to_string()));
    }
}
