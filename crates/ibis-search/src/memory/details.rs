//! Typed memory `details` (C7, ddofds fase 2 parte 3): the per-kind
//! structured attributes stored next to the free-text memory and filterable
//! at retrieval.
//!
//! Rubric (L3 §C7 — required keys are enforced, the rest is optional):
//! - `decision`   → `scope` (required), `alternatives[]`, `tradeoffs`
//! - `fix`        → `root_cause` (required), `symptom`, `remedy`
//! - `constraint` → `applies_to[]` (required), `until`
//! - `rule`       → `enforcement` (required)
//!
//! The stored shape is `details: option<object> FLEXIBLE`; this module owns
//! the boundary conversion (tool JSON → bound Surreal values → dotted field
//! paths) so the rest of the memory lane never hand-digests JSON.

use ibis_db::value::{Number, Value};

use super::redaction;

/// WQ-12 T1.3: the review marker stored at `details.review` on a typed
/// memory. `accepted` is durable truth; `pending` is visible only to the
/// review queue; `rejected` is the archive trail of a reviewed-away row.
pub const REVIEW_ACCEPTED: &str = "accepted";
pub const REVIEW_PENDING: &str = "pending";
pub const REVIEW_REJECTED: &str = "rejected";

/// Confidence floor for an evidence-backed promotion (D1). Shared with the
/// session extractor so the automatic and the reviewed paths cannot drift.
pub const REVIEW_CONFIDENCE_FLOOR: f64 = 0.75;

/// WQ-12 F5: cap on the structured evidence entries kept in
/// `details.evidence` / `details.evidence_json`. The newest entries win;
/// older entries are evicted once the cap is reached, so a long-lived memory
/// cannot grow without bound.
pub const REVIEW_EVIDENCE_CAP: usize = 32;

/// Stable `kind` for the human evidence appended by `memory_review accept`
/// and `memory_promote`.
pub const REVIEW_EVIDENCE_KIND: &str = "human";

/// The review marker of one memory (`""` when absent, e.g. legacy rows).
pub fn review_state(details: &serde_json::Value) -> &str {
    details
        .get("review")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("")
}

/// `true` when the row is waiting for a human review.
pub fn review_is_pending(details: &serde_json::Value) -> bool {
    review_state(details).eq_ignore_ascii_case(REVIEW_PENDING)
}

/// Number of structured evidence entries on a memory (`details.evidence_json`
/// and `details.evidence`, whichever form carries more).
///
/// The extractor stores `evidence_json` as a **serialized JSON string** (an
/// array of `{kind, ref, excerpt}` objects) and `evidence` as an array of
/// `kind:ref — excerpt` strings. Legacy rows may carry `evidence_json` as a
/// real array. Both forms are parsed; a missing/empty/malformed value falls
/// back to the other key, and a row without either counts as zero.
pub fn evidence_count(details: &serde_json::Value) -> usize {
    let structured = evidence_structured_entries(details.get("evidence_json")).len();
    let flat = evidence_flat_entries(details.get("evidence")).len();
    // The two forms normally mirror each other. A legacy/partially-written row
    // may carry only one (or a shorter one), so the count is the larger of the
    // two rather than a sum: no double counting, no silent undercount.
    structured.max(flat)
}

/// The flat `details.evidence` strings (`[]` for a missing/legacy value). A
/// scalar string is tolerated and upgraded to a one-item list on write.
fn evidence_flat_entries(value: Option<&serde_json::Value>) -> Vec<String> {
    match value {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_string)
            .collect(),
        Some(serde_json::Value::String(item)) if !item.trim().is_empty() => vec![item.clone()],
        _ => Vec::new(),
    }
}

/// The structured `details.evidence_json` entries, parsing the serialized
/// string form and tolerating the legacy array form.
fn evidence_structured_entries(value: Option<&serde_json::Value>) -> Vec<serde_json::Value> {
    match value {
        Some(serde_json::Value::String(raw)) => serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .and_then(|parsed| parsed.as_array().cloned())
            .unwrap_or_default(),
        Some(serde_json::Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

/// WQ-12 F5: appends one human evidence reference to both structured forms.
///
/// - `details.evidence` gains `human:<reference>` (the same `kind:ref` shape
///   the extractor writes).
/// - `details.evidence_json` gains `{kind: "human", ref, excerpt: "",
///   at}`. The container shape is preserved: a serialized JSON string stays a
///   string, a legacy array stays an array.
/// - Secrets are redacted with [`redaction::redact_secrets`] before storing
///   (safer than rejecting the review: the human note still lands, the
///   credential does not).
/// - Deduped by reference and bounded by [`REVIEW_EVIDENCE_CAP`]; a duplicate
///   returns `false` without touching the row.
///
/// Returns `true` when at least one array changed.
pub fn append_review_evidence(details: &mut serde_json::Value, evidence: &str, at: &str) -> bool {
    let redacted = redaction::redact_secrets(evidence.trim());
    let evidence = redacted.text.trim();
    if evidence.is_empty() {
        return false;
    }
    if details.is_null() {
        *details = serde_json::Value::Object(serde_json::Map::new());
    }
    let Some(map) = details.as_object_mut() else {
        return false;
    };

    let flat_entry = format!("{REVIEW_EVIDENCE_KIND}:{evidence}");
    let mut changed = false;

    let mut flat = evidence_flat_entries(map.get("evidence"));
    if !flat.iter().any(|item| item == &flat_entry) {
        flat.push(flat_entry.clone());
        if flat.len() > REVIEW_EVIDENCE_CAP {
            flat.drain(0..flat.len() - REVIEW_EVIDENCE_CAP);
        }
        map.insert(
            "evidence".to_string(),
            serde_json::Value::Array(flat.into_iter().map(serde_json::Value::String).collect()),
        );
        changed = true;
    }

    let current_json = map.get("evidence_json").cloned();
    let string_shape = !matches!(current_json, Some(serde_json::Value::Array(_)));
    let mut structured = evidence_structured_entries(current_json.as_ref());
    let duplicate = structured.iter().any(|item| match item {
        serde_json::Value::Object(object) => {
            object
                .get("kind")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case(REVIEW_EVIDENCE_KIND))
                && object.get("ref").and_then(serde_json::Value::as_str) == Some(evidence)
        }
        serde_json::Value::String(item) => item == evidence || item == &flat_entry,
        _ => false,
    });
    if !duplicate {
        let mut object = serde_json::Map::new();
        object.insert(
            "kind".to_string(),
            serde_json::Value::String(REVIEW_EVIDENCE_KIND.to_string()),
        );
        object.insert(
            "ref".to_string(),
            serde_json::Value::String(evidence.to_string()),
        );
        object.insert(
            "excerpt".to_string(),
            serde_json::Value::String(String::new()),
        );
        if !at.trim().is_empty() {
            object.insert(
                "at".to_string(),
                serde_json::Value::String(at.trim().to_string()),
            );
        }
        structured.push(serde_json::Value::Object(object));
        if structured.len() > REVIEW_EVIDENCE_CAP {
            structured.drain(0..structured.len() - REVIEW_EVIDENCE_CAP);
        }
        let stored = if string_shape {
            match serde_json::to_string(&structured) {
                Ok(serialized) => serde_json::Value::String(serialized),
                Err(_) => serde_json::Value::Array(structured),
            }
        } else {
            serde_json::Value::Array(structured)
        };
        map.insert("evidence_json".to_string(), stored);
        changed = true;
    }

    changed
}

/// Converts plain JSON into the bound-value form (arrays and objects
/// included). Used by the review writer to persist the structured evidence
/// arrays without hand-building nested Surreal values.
pub fn json_to_surreal_value(value: &serde_json::Value) -> Option<Value> {
    match value {
        serde_json::Value::Null => Some(Value::None),
        serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => scalar_value(value),
        serde_json::Value::Array(items) => {
            let mut converted = Vec::with_capacity(items.len());
            for item in items {
                converted.push(json_to_surreal_value(item)?);
            }
            Some(Value::from_t(converted))
        }
        serde_json::Value::Object(map) => {
            let mut object = ibis_db::value::Object::new();
            for (key, item) in map {
                object.insert(key.clone(), json_to_surreal_value(item)?);
            }
            Some(Value::Object(object))
        }
    }
}

/// How a read path treats `details.review`.
///
/// - [`ReviewFilter::Default`] keeps every row except `pending` (legacy rows
///   without a marker stay visible, so the filter is additive).
/// - [`ReviewFilter::Pending`] is the review queue.
/// - [`ReviewFilter::Accepted`] keeps accepted + legacy rows.
/// - [`ReviewFilter::All`] is the explicit unfiltered browse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReviewFilter {
    #[default]
    Default,
    Pending,
    Accepted,
    All,
}

impl ReviewFilter {
    /// Parses the tool/CLI value; empty means the default.
    pub fn parse(value: &str) -> Result<ReviewFilter, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "default" => Ok(ReviewFilter::Default),
            "pending" => Ok(ReviewFilter::Pending),
            "accepted" => Ok(ReviewFilter::Accepted),
            "all" => Ok(ReviewFilter::All),
            other => Err(format!(
                "review must be default, pending, accepted, or all, got {other:?}"
            )),
        }
    }

    /// The config/API-facing name.
    pub fn as_str(&self) -> &'static str {
        match self {
            ReviewFilter::Default => "default",
            ReviewFilter::Pending => "pending",
            ReviewFilter::Accepted => "accepted",
            ReviewFilter::All => "all",
        }
    }

    /// SQL predicate, or `None` for the unfiltered browse. Code-controlled
    /// literals only, so it is safe to interpolate.
    pub fn sql(&self) -> Option<&'static str> {
        match self {
            ReviewFilter::Default => Some("(details.review = NONE OR details.review != 'pending')"),
            ReviewFilter::Pending => Some("details.review = 'pending'"),
            ReviewFilter::Accepted => {
                Some("(details.review = NONE OR details.review = 'accepted')")
            }
            ReviewFilter::All => None,
        }
    }

    /// Rust-side guard applied after the query (belt and braces: the SQL
    /// predicate is the fast path, this is the correctness gate).
    pub fn keeps(&self, details: &serde_json::Value) -> bool {
        let state = review_state(details).to_ascii_lowercase();
        match self {
            ReviewFilter::Default => state != REVIEW_PENDING,
            ReviewFilter::Pending => state == REVIEW_PENDING,
            ReviewFilter::Accepted => state.is_empty() || state == REVIEW_ACCEPTED,
            ReviewFilter::All => true,
        }
    }
}

/// Policy behind `memory.schema_enforcement` (`warn` | `strict`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SchemaEnforcement {
    /// Log a warning and accept the partial `details` (pre-1.0 rollout).
    #[default]
    Warn,
    /// Reject the write when a per-kind required key is missing.
    Strict,
}

impl SchemaEnforcement {
    /// Parses the config value (`None` = unknown).
    pub fn parse(value: &str) -> Option<SchemaEnforcement> {
        match value.trim().to_lowercase().as_str() {
            "" | "warn" => Some(SchemaEnforcement::Warn),
            "strict" => Some(SchemaEnforcement::Strict),
            _ => None,
        }
    }

    /// Resolves the config value; unknown non-empty values log a warning and
    /// fall back to the warn default.
    pub fn resolve(value: &str) -> SchemaEnforcement {
        match SchemaEnforcement::parse(value) {
            Some(mode) => mode,
            None => {
                if !value.trim().is_empty() {
                    tracing::warn!("unknown memory.schema_enforcement value {value:?}; using warn");
                }
                SchemaEnforcement::Warn
            }
        }
    }

    /// Config-facing name.
    pub fn as_str(&self) -> &'static str {
        match self {
            SchemaEnforcement::Warn => "warn",
            SchemaEnforcement::Strict => "strict",
        }
    }
}

/// The minimal required key per kind (the L3 rubric; other rubric keys stay
/// optional so details never has to be complete to be useful).
pub fn required_details_keys(kind: &str) -> &'static [&'static str] {
    match kind.trim().to_lowercase().as_str() {
        "decision" => &["scope"],
        "fix" => &["root_cause"],
        "constraint" => &["applies_to"],
        "rule" => &["enforcement"],
        // C8: the three invariants a hand-written observation cannot
        // fabricate — signature identity, evidence identity, membership.
        // Safe for `capture_observation`/distillation because validation
        // passes on null details and those writers never set them for
        // observation rows.
        "observation" => &["signature_hash", "evidence_hash", "members"],
        _ => &[],
    }
}

fn key_is_empty(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::String(s) => s.trim().is_empty(),
        serde_json::Value::Array(a) => a.is_empty(),
        serde_json::Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

/// Validates the per-kind required keys. `null` details pass (the field is
/// optional); a non-object details value fails.
pub fn validate_memory_details(kind: &str, details: &serde_json::Value) -> Result<(), String> {
    if details.is_null() {
        return Ok(());
    }
    let serde_json::Value::Object(map) = details else {
        return Err("details must be a JSON object".to_string());
    };
    // WQ-12 T0.2: a session-capture observation is a deterministic digest, not
    // a C8 derived component; its required invariant is the idempotency hash.
    if kind.trim().eq_ignore_ascii_case("observation")
        && map
            .get("capture")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|capture| !capture.trim().is_empty())
    {
        return if map
            .get("capture_hash")
            .is_some_and(|value| !key_is_empty(value))
        {
            Ok(())
        } else {
            Err(
                "details for an observation with capture requires a non-empty capture_hash"
                    .to_string(),
            )
        };
    }
    let missing: Vec<&str> = required_details_keys(kind)
        .iter()
        .copied()
        .filter(|key| map.get(*key).is_none_or(key_is_empty))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "details for kind {kind:?} missing required key(s): {}",
            missing.join(", ")
        ))
    }
}

/// Details keys become dotted field names, so they must be identifiers
/// (`[A-Za-z0-9_]+`) — anything else could smuggle SurrealQL through the
/// field path.
pub fn key_is_safe(key: &str) -> bool {
    !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn scalar_value(value: &serde_json::Value) -> Option<Value> {
    match value {
        serde_json::Value::String(s) => Some(Value::String(s.clone())),
        serde_json::Value::Bool(b) => Some(Value::Bool(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(Value::Number(Number::Int(i)))
            } else {
                n.as_f64().map(|f| Value::Number(Number::Float(f)))
            }
        }
        _ => None,
    }
}

/// One scalar `details` equality-filter value (string / number / boolean).
pub fn details_filter_value(value: &serde_json::Value) -> Option<Value> {
    scalar_value(value)
}

fn flatten_into(
    details: &serde_json::Value,
    prefix: &str,
    include_null: bool,
    out: &mut Vec<(String, Value)>,
) -> Result<(), String> {
    let serde_json::Value::Object(map) = details else {
        return Err("details must be a JSON object".to_string());
    };
    for (key, value) in map {
        if !key_is_safe(key) {
            return Err(format!(
                "details key {key:?} must match [A-Za-z0-9_]+ (it becomes a field path)"
            ));
        }
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            serde_json::Value::Object(_) => flatten_into(value, &path, include_null, out)?,
            serde_json::Value::Array(items) => {
                let mut converted = Vec::with_capacity(items.len());
                for item in items {
                    let Some(v) = scalar_value(item) else {
                        return Err(format!(
                            "details.{path} arrays may hold only strings, numbers or booleans"
                        ));
                    };
                    converted.push(v);
                }
                out.push((path, Value::from_t(converted)));
            }
            serde_json::Value::Null => {
                if include_null {
                    out.push((path, Value::None));
                }
            }
            other => match scalar_value(other) {
                Some(v) => out.push((path, v)),
                None => return Err(format!("details.{path} has an unsupported value")),
            },
        }
    }
    Ok(())
}

/// Flattens a details object into `(dotted_path, bound_value)` pairs, one per
/// leaf; `null` leaves are skipped. Nested objects flatten recursively
/// (`details.a.b`), arrays must hold scalars.
pub fn details_fields(details: &serde_json::Value) -> Result<Vec<(String, Value)>, String> {
    let mut out = Vec::new();
    flatten_into(details, "", false, &mut out)?;
    Ok(out)
}

/// Like [`details_fields`] but keeps `null` leaves as `Value::None` so an
/// update can clear individual keys (`details.key = NONE`).
pub fn details_fields_including_null(
    details: &serde_json::Value,
) -> Result<Vec<(String, Value)>, String> {
    let mut out = Vec::new();
    flatten_into(details, "", true, &mut out)?;
    Ok(out)
}

fn value_to_json(value: &Value) -> serde_json::Value {
    match value {
        Value::None | Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::Number(n) => {
            if let Some(i) = n.to_int() {
                serde_json::Value::Number(i.into())
            } else if let Some(f) = n.to_f64() {
                serde_json::Number::from_f64(f)
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            }
        }
        Value::Array(items) => serde_json::Value::Array(items.iter().map(value_to_json).collect()),
        Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), value_to_json(v)))
                .collect(),
        ),
        _ => serde_json::Value::Null,
    }
}

/// Decodes a projected `details` value into plain JSON for the API surface.
pub fn details_json_from_value(value: &Value) -> serde_json::Value {
    value_to_json(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforcement_parses_config_values() {
        assert_eq!(
            SchemaEnforcement::parse("warn"),
            Some(SchemaEnforcement::Warn)
        );
        assert_eq!(
            SchemaEnforcement::parse("STRICT"),
            Some(SchemaEnforcement::Strict)
        );
        assert_eq!(SchemaEnforcement::parse(""), Some(SchemaEnforcement::Warn));
        assert_eq!(SchemaEnforcement::parse("nonsense"), None);
        assert_eq!(
            SchemaEnforcement::resolve("nonsense"),
            SchemaEnforcement::Warn
        );
        assert_eq!(SchemaEnforcement::default(), SchemaEnforcement::Warn);
        assert_eq!(SchemaEnforcement::Warn.as_str(), "warn");
        assert_eq!(SchemaEnforcement::Strict.as_str(), "strict");
    }

    #[test]
    fn required_matrix_is_the_l3_rubric() {
        assert_eq!(required_details_keys("decision"), &["scope"]);
        assert_eq!(required_details_keys("fix"), &["root_cause"]);
        assert_eq!(required_details_keys("constraint"), &["applies_to"]);
        assert_eq!(required_details_keys("rule"), &["enforcement"]);
        assert!(required_details_keys("fact").is_empty());
        assert!(required_details_keys("gotcha").is_empty());
        // Case/whitespace tolerant like the kind normalization.
        assert_eq!(required_details_keys(" Decision "), &["scope"]);
    }

    #[test]
    fn validation_checks_only_the_minimal_key() {
        let full = serde_json::json!({"scope": "billing", "tradeoffs": "x"});
        assert!(validate_memory_details("decision", &full).is_ok());
        // The other rubric keys stay optional.
        assert!(
            validate_memory_details("decision", &serde_json::json!({"scope": "billing"})).is_ok()
        );
        let missing = validate_memory_details("decision", &serde_json::json!({"tradeoffs": "x"}));
        assert!(missing.unwrap_err().contains("scope"));
        // Empty required values count as missing.
        assert!(validate_memory_details("fix", &serde_json::json!({"root_cause": "  "})).is_err());
        assert!(
            validate_memory_details("constraint", &serde_json::json!({"applies_to": []})).is_err()
        );
        // Optional kinds accept anything object-shaped; null passes.
        assert!(validate_memory_details("fact", &serde_json::json!({})).is_ok());
        assert!(validate_memory_details("decision", &serde_json::Value::Null).is_ok());
        assert!(validate_memory_details("decision", &serde_json::json!(["no"])).is_err());
    }

    #[test]
    fn flatten_emits_dotted_paths_and_scalars() {
        let details = serde_json::json!({
            "scope": "billing",
            "tradeoffs": "latency vs cost",
            "alternatives": ["cache", "batch"],
            "nested": {"a": true, "b": 2.5},
            "empty": null
        });
        let fields = details_fields(&details).expect("flatten");
        let paths: Vec<&str> = fields.iter().map(|(p, _)| p.as_str()).collect();
        assert!(paths.contains(&"scope"));
        assert!(paths.contains(&"alternatives"));
        assert!(paths.contains(&"nested.a"));
        assert!(paths.contains(&"nested.b"));
        assert!(!paths.contains(&"empty"), "null leaves skip on write");
        let nested_b = fields.iter().find(|(p, _)| p == "nested.b").unwrap();
        assert_eq!(nested_b.1, Value::Number(Number::Float(2.5)));
        let alts = fields.iter().find(|(p, _)| p == "alternatives").unwrap();
        assert!(matches!(&alts.1, Value::Array(a) if a.len() == 2));
    }

    #[test]
    fn flatten_rejects_unsafe_keys_and_non_scalar_arrays() {
        assert!(details_fields(&serde_json::json!({"bad key": 1})).is_err());
        assert!(details_fields(&serde_json::json!({"a; DROP": 1})).is_err());
        assert!(details_fields(&serde_json::json!({"items": [{"x": 1}]})).is_err());
        assert!(details_fields(&serde_json::json!(["not", "an", "object"])).is_err());
    }

    #[test]
    fn including_null_keeps_clears() {
        let fields = details_fields_including_null(&serde_json::json!({"scope": null, "x": 1}))
            .expect("flatten");
        assert_eq!(fields.len(), 2);
        let scope = fields.iter().find(|(p, _)| p == "scope").unwrap();
        assert_eq!(scope.1, Value::None);
    }

    #[test]
    fn json_roundtrip_through_surreal_values() {
        let details = serde_json::json!({
            "scope": "billing",
            "count": 3,
            "ratio": 0.5,
            "ok": true,
            "alternatives": ["a", "b"]
        });
        let fields = details_fields(&details).expect("flatten");
        let mut map = ibis_db::value::Object::new();
        for (path, value) in fields {
            if path == "scope" {
                map.insert("scope".to_string(), value);
            }
        }
        let decoded = details_json_from_value(&Value::Object(map));
        assert_eq!(decoded, serde_json::json!({"scope": "billing"}));
        assert_eq!(
            details_json_from_value(&Value::from_t(vec![
                Value::String("a".into()),
                Value::Number(Number::Int(2)),
            ])),
            serde_json::json!(["a", 2])
        );
        assert_eq!(
            details_json_from_value(&Value::None),
            serde_json::Value::Null
        );
    }

    #[test]
    fn review_filter_parses_and_pins_the_sql() {
        assert_eq!(ReviewFilter::parse(""), Ok(ReviewFilter::Default));
        assert_eq!(ReviewFilter::parse(" DEFAULT "), Ok(ReviewFilter::Default));
        assert_eq!(ReviewFilter::parse("pending"), Ok(ReviewFilter::Pending));
        assert_eq!(ReviewFilter::parse("Accepted"), Ok(ReviewFilter::Accepted));
        assert_eq!(ReviewFilter::parse("all"), Ok(ReviewFilter::All));
        assert!(ReviewFilter::parse("maybe").is_err());

        assert_eq!(ReviewFilter::default().as_str(), "default");
        assert!(ReviewFilter::default()
            .sql()
            .unwrap()
            .contains("details.review != 'pending'"));
        assert_eq!(
            ReviewFilter::Pending.sql(),
            Some("details.review = 'pending'")
        );
        assert!(ReviewFilter::Accepted
            .sql()
            .unwrap()
            .contains("details.review = 'accepted'"));
        assert_eq!(ReviewFilter::All.sql(), None);
    }

    #[test]
    fn review_filter_keeps_legacy_and_pending_rows_apart() {
        let legacy = serde_json::json!({"scope": "billing"});
        let pending = serde_json::json!({"review": "pending"});
        let accepted = serde_json::json!({"review": "accepted"});
        let rejected = serde_json::json!({"review": "rejected"});

        assert_eq!(review_state(&legacy), "");
        assert!(!review_is_pending(&legacy));
        assert!(review_is_pending(&pending));
        assert_eq!(review_state(&pending), REVIEW_PENDING);

        assert!(ReviewFilter::Default.keeps(&legacy));
        assert!(!ReviewFilter::Default.keeps(&pending));
        assert!(ReviewFilter::Default.keeps(&accepted));

        assert!(!ReviewFilter::Pending.keeps(&legacy));
        assert!(ReviewFilter::Pending.keeps(&pending));

        assert!(ReviewFilter::Accepted.keeps(&legacy));
        assert!(ReviewFilter::Accepted.keeps(&accepted));
        assert!(!ReviewFilter::Accepted.keeps(&pending));
        assert!(!ReviewFilter::Accepted.keeps(&rejected));

        assert!(ReviewFilter::All.keeps(&pending));
    }

    #[test]
    fn evidence_count_parses_the_serialized_and_legacy_shapes() {
        let serialized = serde_json::json!({
            "evidence_json": "[{\"kind\":\"test\",\"ref\":\"a\",\"excerpt\":\"\"},\
                {\"kind\":\"file\",\"ref\":\"b\",\"excerpt\":\"\"}]",
            "evidence": ["test:a", "file:b"]
        });
        assert_eq!(evidence_count(&serialized), 2);

        let legacy_array = serde_json::json!({
            "evidence_json": [{"kind": "test", "ref": "a"}],
            "evidence": ["test:a"]
        });
        assert_eq!(evidence_count(&legacy_array), 1);

        let flat_only = serde_json::json!({"evidence": ["test:a", "file:b"]});
        assert_eq!(evidence_count(&flat_only), 2);

        let malformed = serde_json::json!({
            "evidence_json": "not json",
            "evidence": ["test:a"]
        });
        assert_eq!(evidence_count(&malformed), 1);

        // A partially-written row (one form behind) is counted from the fuller
        // form, never summed.
        let partial = serde_json::json!({
            "evidence_json": "[{\"kind\":\"human\",\"ref\":\"docs/x.md\"}]",
            "evidence": ["test:a", "human:docs/x.md"]
        });
        assert_eq!(evidence_count(&partial), 2);

        assert_eq!(evidence_count(&serde_json::json!({})), 0);
        assert_eq!(
            evidence_count(&serde_json::json!({"evidence_json": "[]", "evidence": []})),
            0
        );
    }

    #[test]
    fn append_review_evidence_keeps_the_string_shape_and_dedupes() {
        let mut details = serde_json::json!({
            "evidence": ["test: existing"],
            "evidence_json": "[{\"kind\":\"test\",\"ref\":\"existing\",\"excerpt\":\"\"}]"
        });
        assert!(append_review_evidence(
            &mut details,
            "docs/adr/0001.md",
            "2026-11-23T10:00:00Z"
        ));
        let flat = details["evidence"].as_array().expect("flat array");
        assert_eq!(flat.len(), 2);
        assert_eq!(flat[1], "human:docs/adr/0001.md");

        let raw = details["evidence_json"]
            .as_str()
            .expect("the serialized string shape is preserved");
        let structured: serde_json::Value = serde_json::from_str(raw).expect("valid JSON");
        let items = structured.as_array().expect("array");
        assert_eq!(items.len(), 2);
        assert_eq!(items[1]["kind"], REVIEW_EVIDENCE_KIND);
        assert_eq!(items[1]["ref"], "docs/adr/0001.md");
        assert_eq!(items[1]["excerpt"], "");
        assert_eq!(items[1]["at"], "2026-11-23T10:00:00Z");
        assert_eq!(evidence_count(&details), 2);

        let before = details.clone();
        assert!(!append_review_evidence(
            &mut details,
            "docs/adr/0001.md",
            "2026-11-24T10:00:00Z"
        ));
        assert_eq!(details, before, "a replay must not grow either array");

        assert!(append_review_evidence(&mut details, "test: auth_flow", ""));
        assert_eq!(evidence_count(&details), 3);
    }

    #[test]
    fn append_review_evidence_preserves_the_legacy_array_shape() {
        let mut details = serde_json::json!({
            "evidence_json": [{"kind": "test", "ref": "a", "excerpt": ""}],
            "evidence": ["test:a"]
        });
        assert!(append_review_evidence(&mut details, "docs/x.md", ""));
        let items = details["evidence_json"]
            .as_array()
            .expect("the legacy array shape is preserved");
        assert_eq!(items.len(), 2);
        assert_eq!(items[1]["kind"], REVIEW_EVIDENCE_KIND);
        assert_eq!(items[1]["ref"], "docs/x.md");
        assert!(items[1].get("at").is_none(), "no timestamp when absent");
        assert_eq!(evidence_count(&details), 2);
    }

    #[test]
    fn append_review_evidence_is_bounded_and_redacts_secrets() {
        let mut details = serde_json::json!({"evidence": [], "evidence_json": "[]"});
        for index in 0..REVIEW_EVIDENCE_CAP {
            assert!(append_review_evidence(
                &mut details,
                &format!("ref:{index}"),
                ""
            ));
        }
        assert_eq!(evidence_count(&details), REVIEW_EVIDENCE_CAP);

        assert!(append_review_evidence(&mut details, "ref:newest", ""));
        assert_eq!(evidence_count(&details), REVIEW_EVIDENCE_CAP);
        let flat = details["evidence"].as_array().expect("flat array");
        assert_eq!(flat.first().expect("first"), "human:ref:1");
        assert_eq!(flat.last().expect("last"), "human:ref:newest");

        let mut null = serde_json::Value::Null;
        assert!(append_review_evidence(
            &mut null,
            "OPENAI_API_KEY=sk-proj-1234567890abcdefghijklmnop",
            ""
        ));
        let text = null.to_string();
        assert!(
            !text.contains("1234567890abcdefghijklmnop"),
            "the secret must not survive: {text}"
        );
        assert!(text.contains(super::redaction::REDACTED_PREFIX), "{text}");
        assert_eq!(evidence_count(&null), 1);
    }

    #[test]
    fn json_to_surreal_value_keeps_nested_objects() {
        let json = serde_json::json!({"a": [{"b": "c"}], "n": 2});
        let value = json_to_surreal_value(&json).expect("convert");
        assert_eq!(details_json_from_value(&value), json);
    }
}
