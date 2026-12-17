//! WQ-12 T1.2 — multi-candidate session extraction.
//!
//! One bounded session digest is the input; the output is a small list of
//! durable memories, each with an explicit action, kind, evidence and
//! (optional) merge/supersede target. The prompt is D13-shaped: byte-stable
//! instructions first, the digest and the candidate window after, the return
//! schema last.
//!
//! Validation is deliberately per-candidate: a malformed candidate is dropped
//! (or downgraded to `review=pending`) without losing the others. The only
//! fatal errors are an unreadable response and an invented target id.

use serde::{Deserialize, Serialize};

use ibis_search::memory::redaction::redact_secrets;

/// Hard cap on memories produced by one digest (spec §7.1).
pub const MAX_SESSION_MEMORIES: usize = 8;
/// Cap on evidence entries per memory.
pub const MAX_EVIDENCE_ENTRIES: usize = 8;
/// Cap on a title (chars).
pub const MAX_TITLE_CHARS: usize = 200;
/// Cap on content (chars); the store applies its own bound too.
pub const MAX_CONTENT_CHARS: usize = 4_000;
/// Cap on an evidence ref (chars).
pub const MAX_EVIDENCE_REF_CHARS: usize = 512;
/// Cap on an evidence excerpt (chars).
pub const MAX_EVIDENCE_EXCERPT_CHARS: usize = 300;
/// Confidence floor for an auto-`current` memory (shared with the T1.3
/// review/promotion gate so the two paths cannot drift).
pub const AUTO_CURRENT_CONFIDENCE: f64 = ibis_search::memory::details::REVIEW_CONFIDENCE_FLOOR;

/// Kinds the session extractor may create (spec §7.1).
pub const VALID_SESSION_KINDS: [&str; 5] = ["decision", "fix", "rule", "constraint", "gotcha"];

/// Actions the session extractor may return.
pub const VALID_SESSION_ACTIONS: [&str; 4] = ["create", "merge", "noise", "supersede"];

/// Evidence kinds the prompt accepts.
pub const VALID_EVIDENCE_KINDS: [&str; 4] = ["file", "commit", "test", "log"];

/// D13: the byte-stable instructions block. Two digests must share this exact
/// prefix; only the digest/candidates/schema after it vary.
pub const SESSION_EXTRACT_INSTRUCTIONS: &str = r#"Extract durable project memory from one bounded session digest.
Return at most 8 memories. A digest may produce zero memories; use action "noise" for routine work, read-only exploration, formatting, or transient chatter.
Allowed kinds: decision, fix, rule, constraint, gotcha.
Classify by the role of the information:
- decision: an explicit choice ("we decided", "we chose", "the plan is").
- rule: a standing instruction for future work ("never", "always", "from now on").
- constraint: a hard external limit ("must stay", "cannot", "not supported").
- fix: a root cause plus a remedy.
- gotcha: a surprising, reproducible behavior.
If one user statement contains both a decision and a rule, emit both.
Fill the kind-specific details: decision -> scope (required); fix -> root_cause (required); rule -> enforcement (required); constraint -> applies_to (required, array of strings).
Write the title as an imperative, standalone sentence. Keep the user's wording for a rule/decision when it is clear. Write the content standalone and actionable; never refer to "above" or to the digest.
Use action "merge" only when a supplied candidate expresses the same durable fact; merge_with must be that candidate's exact ID.
Use action "supersede" only when the digest contradicts a supplied candidate; supersedes must be that candidate's exact ID.
Evidence must cite a file path, commit SHA, test name, or log reference that appears in the digest. For an explicit user decision/rule/constraint, cite the user statement as evidence with kind "log" and ref "user statement". Never invent a ref.
Never include credentials, tokens, or secrets; the digest is already redacted, do not reconstruct a secret.
"#;

/// One evidence item in the model output.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SessionEvidence {
    #[serde(default)]
    pub kind: String,
    #[serde(default, rename = "ref")]
    pub reference: String,
    #[serde(default)]
    pub excerpt: String,
}

/// One memory candidate in the model output.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ExtractedMemory {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub confidence: f64,
    #[serde(default, rename = "merge_with")]
    pub merge_with: String,
    #[serde(default)]
    pub supersedes: String,
    #[serde(default)]
    pub details: serde_json::Value,
    #[serde(default)]
    pub evidence: Vec<SessionEvidence>,
    #[serde(default, rename = "valid_until")]
    pub valid_until: String,
}

/// The response envelope (`{"memories":[…]}`). `memories: null` is tolerated
/// as an empty list: a model may decline to emit anything.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SessionExtractResponse {
    #[serde(default, deserialize_with = "deserialize_memories")]
    pub memories: Vec<ExtractedMemory>,
}

fn deserialize_memories<'de, D>(deserializer: D) -> Result<Vec<ExtractedMemory>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let memories = Option::<Vec<ExtractedMemory>>::deserialize(deserializer)?;
    Ok(memories.unwrap_or_default())
}

/// One duplicate candidate offered to the extractor.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SessionCandidate {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    pub score: f64,
}

/// Per-candidate validation outcome: warnings are non-fatal (the memory is
/// stored with `review=pending`); `Err` drops the candidate.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CandidateValidation {
    pub warnings: Vec<String>,
}

impl CandidateValidation {
    pub fn has_warnings(&self) -> bool {
        !self.warnings.is_empty()
    }
}

/// Assembles the extract prompt (D13: instructions → digest → candidates →
/// return schema last).
pub fn build_session_extract_prompt(digest: &str, candidates_json: &str) -> String {
    format!(
        "{SESSION_EXTRACT_INSTRUCTIONS}\nSESSION DIGEST:\n{digest}\n\nPOSSIBLE DUPLICATES:\n{candidates_json}\n\nReturn only JSON:\n{{\"memories\":[{{\"action\":\"create|merge|noise|supersede\",\"kind\":\"decision|fix|rule|constraint|gotcha\",\"title\":\"...\",\"content\":\"...\",\"confidence\":0.0,\"merge_with\":\"\",\"supersedes\":\"\",\"details\":{{}},\"evidence\":[{{\"kind\":\"file|commit|test|log\",\"ref\":\"...\",\"excerpt\":\"\"}}],\"valid_until\":\"\"}}]}}"
    )
}

/// Parses the model response. Fenced JSON and a prose prefix/suffix are
/// tolerated; the first parseable `{"memories": …}` object wins.
pub fn parse_session_extract_response(text: &str) -> Result<Vec<ExtractedMemory>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("session extraction response is empty".to_string());
    }
    let mut candidates = Vec::new();
    let mut parsed = false;
    for candidate in [strip_fences(text), text.to_string()] {
        if let Ok(response) = serde_json::from_str::<SessionExtractResponse>(&candidate) {
            candidates = response.memories;
            parsed = true;
            break;
        }
        if let Some(json) = first_json_object(&candidate) {
            if let Ok(response) = serde_json::from_str::<SessionExtractResponse>(json) {
                candidates = response.memories;
                parsed = true;
                break;
            }
        }
    }
    if !parsed {
        return Err("session extraction response has no parseable memories array".to_string());
    }
    for memory in &mut candidates {
        normalize_extracted_memory(memory);
    }
    if candidates.len() > MAX_SESSION_MEMORIES {
        tracing::warn!(
            "session extract returned {} memories; keeping the first {MAX_SESSION_MEMORIES}",
            candidates.len()
        );
        candidates.truncate(MAX_SESSION_MEMORIES);
    }
    Ok(candidates)
}

fn strip_fences(text: &str) -> String {
    let mut text = text.trim().to_string();
    if let Some(stripped) = text.strip_prefix("```json") {
        text = stripped.to_string();
    } else if let Some(stripped) = text.strip_prefix("```") {
        text = stripped.to_string();
    }
    if let Some(stripped) = text.strip_suffix("```") {
        text = stripped.to_string();
    }
    text.trim().to_string()
}

/// Returns the first balanced `{…}` object, tolerating prose around it.
fn first_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, ch) in text[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[start..start + offset + 1]);
                }
            }
            _ => {}
        }
    }
    None
}

fn normalize_extracted_memory(memory: &mut ExtractedMemory) {
    memory.action = memory.action.trim().to_lowercase();
    memory.kind = memory.kind.trim().to_lowercase();
    memory.merge_with = memory.merge_with.trim().to_string();
    memory.supersedes = memory.supersedes.trim().to_string();
    memory.valid_until = memory.valid_until.trim().to_string();
    memory.title = bounded(&memory.title, MAX_TITLE_CHARS);
    memory.content = bounded(&memory.content, MAX_CONTENT_CHARS);
    if memory.title.is_empty() && !memory.content.is_empty() {
        memory.title = first_line(&memory.content, MAX_TITLE_CHARS);
    }
    if !memory.confidence.is_finite() || memory.confidence <= 0.0 || memory.confidence > 1.0 {
        memory.confidence = 0.6;
    }
    if memory.details.is_null() || !memory.details.is_object() {
        memory.details = serde_json::json!({});
    }
    memory.evidence = memory
        .evidence
        .iter()
        .take(MAX_EVIDENCE_ENTRIES)
        .filter_map(|evidence| {
            let kind = evidence.kind.trim().to_lowercase();
            let reference = bounded(&evidence.reference, MAX_EVIDENCE_REF_CHARS);
            if reference.is_empty() {
                return None;
            }
            Some(SessionEvidence {
                kind: if VALID_EVIDENCE_KINDS.contains(&kind.as_str()) {
                    kind
                } else {
                    "other".to_string()
                },
                reference,
                excerpt: bounded(&evidence.excerpt, MAX_EVIDENCE_EXCERPT_CHARS),
            })
        })
        .collect();
}

/// Defense in depth: the digest is already redacted, but a model can echo or
/// hallucinate a credential. Redact the title/content/evidence and every
/// string leaf in `details` before persistence. The eval deliberately measures
/// the raw model output (it must catch a leak), so this runs on the production
/// path only.
pub fn redact_extracted_memory(memory: &mut ExtractedMemory) {
    memory.title = redact_secrets(&memory.title).text;
    memory.content = redact_secrets(&memory.content).text;
    for evidence in &mut memory.evidence {
        evidence.excerpt = redact_secrets(&evidence.excerpt).text;
    }
    redact_json_strings(&mut memory.details);
}

fn redact_json_strings(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => *text = redact_secrets(text).text,
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_strings(item);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values_mut() {
                redact_json_strings(item);
            }
        }
        _ => {}
    }
}

/// Validates one candidate against the supplied duplicate window. Fatal
/// errors drop the candidate; warnings mark it for `review=pending`.
pub fn validate_extracted_memory(
    memory: &ExtractedMemory,
    candidate_ids: &[String],
) -> Result<CandidateValidation, String> {
    if memory.action == "noise" {
        return Ok(CandidateValidation::default());
    }
    if !VALID_SESSION_ACTIONS.contains(&memory.action.as_str()) {
        return Err(format!(
            "unsupported session extract action {:?}",
            memory.action
        ));
    }
    if !VALID_SESSION_KINDS.contains(&memory.kind.as_str()) {
        return Err(format!("unsupported session memory kind {:?}", memory.kind));
    }
    if memory.content.trim().is_empty() {
        return Err("extracted memory content is empty".to_string());
    }
    if memory.title.trim().is_empty() {
        return Err("extracted memory title is empty".to_string());
    }
    if memory.action == "merge" && !candidate_ids.contains(&memory.merge_with) {
        return Err(format!(
            "merge target {:?} was not a supplied candidate",
            memory.merge_with
        ));
    }
    if memory.action == "supersede" && !candidate_ids.contains(&memory.supersedes) {
        return Err(format!(
            "supersede target {:?} was not a supplied candidate",
            memory.supersedes
        ));
    }
    let mut warnings = Vec::new();
    if !memory.valid_until.is_empty()
        && chrono::DateTime::parse_from_rfc3339(&memory.valid_until).is_err()
    {
        warnings.push(format!("invalid valid_until {:?}", memory.valid_until));
    }
    if let Err(err) =
        ibis_search::memory::details::validate_memory_details(&memory.kind, &memory.details)
    {
        warnings.push(format!("details: {err}"));
    }
    if matches!(memory.kind.as_str(), "fix" | "gotcha") && memory.evidence.is_empty() {
        warnings.push("evidence is required for fix/gotcha".to_string());
    }
    Ok(CandidateValidation { warnings })
}

/// Promotion rule (D1): a memory is auto-`current` only with evidence and
/// enough confidence. Everything else is stored `current` with
/// `details.review=pending`, which the review/promotion task (T1.3) consumes.
pub fn is_evidence_backed(memory: &ExtractedMemory) -> bool {
    is_evidence_backed_with_context(memory, false)
}

/// D1 with the explicit-statement exception: a `decision`/`rule`/`constraint`
/// stated by the user in a digest that carries `explicit_intent` is durable
/// without a file/test citation. `fix`/`gotcha` always need evidence.
pub fn is_evidence_backed_with_context(memory: &ExtractedMemory, explicit_intent: bool) -> bool {
    if memory.confidence < AUTO_CURRENT_CONFIDENCE {
        return false;
    }
    if !memory.evidence.is_empty() {
        return true;
    }
    explicit_intent && matches!(memory.kind.as_str(), "decision" | "rule" | "constraint")
}

/// The `details.review` value for one extracted memory.
pub fn review_state(memory: &ExtractedMemory) -> &'static str {
    review_state_with_context(memory, false)
}

/// D1 review state with the explicit-statement exception.
pub fn review_state_with_context(memory: &ExtractedMemory, explicit_intent: bool) -> &'static str {
    if is_evidence_backed_with_context(memory, explicit_intent) {
        "accepted"
    } else {
        "pending"
    }
}

/// `true` when the digest header lists `explicit_intent` (the user stated a
/// rule/decision/constraint in their own words).
pub fn digest_has_explicit_intent(digest: &str) -> bool {
    digest
        .lines()
        .find(|line| line.starts_with("EVENTS:"))
        .is_some_and(|line| {
            line.trim_start_matches("EVENTS:")
                .split(',')
                .any(|event| event.trim() == "explicit_intent")
        })
}

fn bounded(text: &str, max_chars: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    text.chars().take(max_chars - 1).collect::<String>() + "…"
}

fn first_line(text: &str, max_chars: usize) -> String {
    let line = text.lines().next().unwrap_or(text).trim();
    bounded(line, max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str) -> String {
        id.to_string()
    }

    #[test]
    fn prompt_is_byte_stable_and_schema_last() {
        let a = build_session_extract_prompt("digest A", "[]");
        let b = build_session_extract_prompt("a completely different digest", "[{\"id\":\"x\"}]");
        assert_eq!(
            &a[..SESSION_EXTRACT_INSTRUCTIONS.len()],
            SESSION_EXTRACT_INSTRUCTIONS
        );
        assert_eq!(
            &b[..SESSION_EXTRACT_INSTRUCTIONS.len()],
            SESSION_EXTRACT_INSTRUCTIONS
        );
        assert!(a.ends_with("]}"));
        assert!(a.contains("SESSION DIGEST:\ndigest A"));
        assert!(b.contains("POSSIBLE DUPLICATES:\n[{\"id\":\"x\"}]"));
    }

    #[test]
    fn parses_fenced_multi_memory_response() {
        let text = r#"```json
{"memories":[
  {"action":"create","kind":"rule","title":"Never retry a write more than 3 times","content":"Stop retrying after 3 transaction conflicts.","confidence":0.9,"evidence":[{"kind":"file","ref":"crates/ibis-db/src/exec.rs"}]},
  {"action":"noise","kind":"","title":"","content":"","confidence":0.0}
]}
```"#;
        let memories = parse_session_extract_response(text).expect("parse");
        assert_eq!(memories.len(), 2);
        assert_eq!(memories[0].action, "create");
        assert_eq!(memories[0].kind, "rule");
        assert_eq!(
            memories[0].evidence[0].reference,
            "crates/ibis-db/src/exec.rs"
        );
        assert_eq!(memories[1].action, "noise");
    }

    #[test]
    fn parses_json_with_prose_around_it() {
        let text = r#"Here is the result:
{"memories":[{"action":"create","kind":"fix","title":"Widen the retry predicate","content":"Match both error strings.","confidence":0.8,"evidence":[{"kind":"test","ref":"cargo test -p ibis-db retry"}]}]}
Done."#;
        let memories = parse_session_extract_response(text).expect("parse");
        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0].kind, "fix");
    }

    #[test]
    fn normalizes_defaults_and_bounds() {
        let text = r#"{"memories":[{"action":" CREATE ","kind":" Decision ","title":"","content":"Pick local-first storage.\nMore detail.","confidence":2.0,"details":null,"evidence":[{"kind":"bogus","ref":"  src/lib.rs  ","excerpt":"x"},{"kind":"file","ref":""}]}]}"#;
        let memories = parse_session_extract_response(text).expect("parse");
        let memory = &memories[0];
        assert_eq!(memory.action, "create");
        assert_eq!(memory.kind, "decision");
        assert_eq!(memory.title, "Pick local-first storage.");
        assert_eq!(memory.confidence, 0.6);
        assert_eq!(memory.details, serde_json::json!({}));
        assert_eq!(memory.evidence.len(), 1, "empty refs are dropped");
        assert_eq!(memory.evidence[0].kind, "other");
    }

    #[test]
    fn rejects_unknown_kind_and_invented_targets() {
        let mut memory = ExtractedMemory {
            action: "create".into(),
            kind: "observation".into(),
            title: "t".into(),
            content: "c".into(),
            ..Default::default()
        };
        assert!(validate_extracted_memory(&memory, &[]).is_err());

        memory.kind = "rule".into();
        memory.action = "merge".into();
        memory.merge_with = "memory:invented".into();
        assert!(validate_extracted_memory(&memory, &[candidate("memory:real")]).is_err());

        memory.action = "supersede".into();
        memory.supersedes = "memory:invented".into();
        assert!(validate_extracted_memory(&memory, &[candidate("memory:real")]).is_err());
    }

    #[test]
    fn evidence_rule_marks_pending_without_dropping() {
        let memory = ExtractedMemory {
            action: "create".into(),
            kind: "fix".into(),
            title: "Widen the retry predicate".into(),
            content: "Match both error strings.".into(),
            confidence: 0.9,
            ..Default::default()
        };
        let validation = validate_extracted_memory(&memory, &[]).expect("structurally valid");
        assert!(validation.has_warnings());
        assert!(validation
            .warnings
            .iter()
            .any(|warning| warning.contains("evidence is required")));
        assert!(!is_evidence_backed(&memory));
        assert_eq!(review_state(&memory), "pending");
    }

    #[test]
    fn explicit_intent_promotes_decision_rule_constraint() {
        let digest = "SESSION: s\nHARNESS: cursor\nTURN: 0\nCOMPLETED: true\nFILES: -\nEVENTS: explicit_intent\n---\n[user] From now on, never retry.\n";
        assert!(digest_has_explicit_intent(digest));
        let memory = ExtractedMemory {
            action: "create".into(),
            kind: "rule".into(),
            title: "Never retry more than 3 times".into(),
            content: "Stop after 3 conflicts.".into(),
            confidence: 0.9,
            ..Default::default()
        };
        assert!(is_evidence_backed_with_context(&memory, true));
        assert_eq!(review_state_with_context(&memory, true), "accepted");
        assert!(!is_evidence_backed_with_context(&memory, false));

        let fix = ExtractedMemory {
            kind: "fix".into(),
            ..memory.clone()
        };
        assert!(
            !is_evidence_backed_with_context(&fix, true),
            "fix still needs evidence"
        );
    }

    #[test]
    fn digest_without_explicit_intent_is_not_promoted() {
        let digest = "SESSION: s\nHARNESS: cursor\nTURN: 0\nCOMPLETED: true\nFILES: -\nEVENTS: file_edit\n---\n[user] edit it\n";
        assert!(!digest_has_explicit_intent(digest));
    }

    #[test]
    fn redacts_model_echoed_secrets_before_persistence() {
        let mut memory = ExtractedMemory {
            action: "create".into(),
            kind: "rule".into(),
            title: "Never store sk-1234567890abcdefghijkl".into(),
            content: "The key OPENAI_API_KEY=sk-1234567890abcdefghijkl leaked.".into(),
            details: serde_json::json!({"enforcement": "password=hunter2hunter2"}),
            evidence: vec![SessionEvidence {
                kind: "file".into(),
                reference: "src/lib.rs".into(),
                excerpt: "Authorization: Bearer abcdefghijklmnopqrstuvwxyz".into(),
            }],
            ..Default::default()
        };
        redact_extracted_memory(&mut memory);
        let rendered = serde_json::to_string(&memory).expect("json");
        assert!(
            !rendered.contains("sk-1234567890abcdefghijkl"),
            "{rendered}"
        );
        assert!(!rendered.contains("hunter2hunter2"), "{rendered}");
        assert!(
            !rendered.contains("abcdefghijklmnopqrstuvwxyz"),
            "{rendered}"
        );
        assert!(rendered.contains("[REDACTED"), "{rendered}");
    }

    #[test]
    fn evidence_backed_memory_is_accepted() {
        let memory = ExtractedMemory {
            action: "create".into(),
            kind: "rule".into(),
            title: "Never retry more than 3 times".into(),
            content: "Stop after 3 transaction conflicts.".into(),
            confidence: 0.9,
            evidence: vec![SessionEvidence {
                kind: "file".into(),
                reference: "crates/ibis-db/src/exec.rs".into(),
                excerpt: String::new(),
            }],
            ..Default::default()
        };
        assert!(is_evidence_backed(&memory));
        assert_eq!(review_state(&memory), "accepted");
    }

    #[test]
    fn parses_an_empty_memories_array() {
        let memories = parse_session_extract_response(r#"{"memories":[]}"#).expect("parse");
        assert!(memories.is_empty());
        let memories = parse_session_extract_response(r#"{"memories":null}"#).expect("null parse");
        assert!(memories.is_empty());
    }

    #[test]
    fn caps_the_memory_list() {
        let memories: Vec<String> = (0..12)
            .map(|index| {
                format!(
                    "{{\"action\":\"create\",\"kind\":\"rule\",\"title\":\"Rule {index}\",\"content\":\"Body {index}\",\"confidence\":0.9}}"
                )
            })
            .collect();
        let text = format!("{{\"memories\":[{}]}}", memories.join(","));
        let parsed = parse_session_extract_response(&text).expect("parse");
        assert_eq!(parsed.len(), MAX_SESSION_MEMORIES);
    }
}
