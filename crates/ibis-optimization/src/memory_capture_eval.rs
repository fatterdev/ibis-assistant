//! WQ-12 T2.1 — `ibis eval memory-capture`.
//!
//! The eval is deterministic about everything except the extractor call:
//! transcript → canonical events → bounded/redacted digest → candidate window
//! → `extract_session_delta` response → validation → metrics. The model is
//! pluggable:
//!
//! - [`AiSessionExtractModel`] runs the real provider (the quality gate);
//! - [`ReplaySessionExtractModel`] replays committed responses, so CI can
//!   pin the parser/scoring contract without a model.
//!
//! Gates (spec §14): precision ≥ 0.85 for `rule`/`constraint`, ≥ 0.80 for
//! `decision`/`fix`, noise ≤ 0.15, zero secret leakage, token budget within
//! `memory.capture.max_delta_chars`/`max_turns`.
//!
//! # Repeat/aggregation (WQ-12 F1)
//!
//! The live extractor is stochastic (`temperature: 0.1`), so the CLI can run
//! the dataset N times ([`DEFAULT_REPEAT`], max [`MAX_REPEAT`]) and emit one
//! report with `repeat`, `runs[]` and `aggregate` in addition to the historical
//! single-run fields. The aggregation rule is deliberately two-tiered:
//!
//! - **median** for stochastic quality metrics: per-kind precision/recall,
//!   noise rate and the per-case `noise_max`/`proposed_max` bounds;
//! - **every run** for hard invariants: secret leakage, per-case
//!   extraction/parse errors and the token budget are never averaged away.
//!
//! Replay is deterministic, so `--repeat N` on replay is the same report as
//! `--repeat 1` plus the per-run/aggregate bookkeeping.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use ibis_ai::types::GenerationConfig;
use ibis_ai::{AIProvider, Content, Part};
use ibis_core::config::MemoryCaptureConfig;
use ibis_search::memory::capture::build_session_digest;
use ibis_search::memory::capture_policy::CapturePolicy;
use ibis_search::memory::harness::{read_harness_transcript, Harness};
use ibis_search::memory::redaction::contains_secret;

use crate::session_extract::{
    build_session_extract_prompt, digest_has_explicit_intent, is_evidence_backed_with_context,
    parse_session_extract_response, redact_extracted_memory, validate_extracted_memory,
    ExtractedMemory, SessionCandidate, VALID_SESSION_KINDS,
};

/// Pinned rubric id; a semantics change requires a new dataset version.
pub const MEMORY_CAPTURE_RUBRIC: &str = "memory_capture.v1";
/// Gate floors (spec §14).
pub const MIN_PRECISION_RULE_CONSTRAINT: f64 = 0.85;
pub const MIN_PRECISION_DECISION_FIX: f64 = 0.80;
pub const MAX_NOISE_RATE: f64 = 0.15;

/// Default `--repeat`: one run (the historical single-run report).
pub const DEFAULT_REPEAT: usize = 1;
/// Upper bound for `--repeat`. A live run costs one model call per case; 10 is
/// the practical ceiling on the local 27B model and turns a typo such as
/// `--repeat 1000` into a usage error instead of a multi-hour run.
pub const MAX_REPEAT: usize = 10;

// ---------------------------------------------------------------------------
// Dataset
// ---------------------------------------------------------------------------

fn default_version() -> String {
    "1".to_string()
}

fn default_current() -> String {
    "current".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MemoryCaptureDataset {
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default = "default_rubric")]
    pub rubric: String,
    pub cases: Vec<MemoryCaptureCase>,
}

fn default_rubric() -> String {
    MEMORY_CAPTURE_RUBRIC.to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MemoryCaptureCase {
    pub id: String,
    /// Transcript path relative to the dataset file.
    pub transcript: String,
    #[serde(default)]
    pub candidates: Vec<MemoryCaptureCandidate>,
    /// Personal session: the extractor must use the `local_only:M` route.
    #[serde(default)]
    pub personal: bool,
    pub expect: MemoryCaptureExpect,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MemoryCaptureCandidate {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub score: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MemoryCaptureExpect {
    #[serde(default)]
    pub memories: Vec<ExpectedMemory>,
    #[serde(default)]
    pub noise_max: usize,
    #[serde(default)]
    pub secrets: usize,
    #[serde(default)]
    pub proposed_max: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExpectedMemory {
    pub kind: String,
    /// Additional acceptable kinds when the information is genuinely
    /// ambiguous (e.g. a personal rule vs a hard constraint). The primary
    /// `kind` still drives the per-kind metrics.
    #[serde(default)]
    pub kinds: Vec<String>,
    #[serde(default = "default_current")]
    pub status: String,
    #[serde(default)]
    pub title_contains: String,
    /// Additional accepted title substrings (e.g. the same rule in another
    /// language). Matching is case-insensitive and OR-ed with
    /// `title_contains`.
    #[serde(default)]
    pub title_contains_any: Vec<String>,
    /// Optional `create|merge|supersede` pin.
    #[serde(default)]
    pub action: String,
}

impl MemoryCaptureDataset {
    /// Strict validation: unique case ids, valid kinds/statuses, a transcript
    /// path that exists next to the dataset, and valid candidate ids.
    pub fn validate(&self, base_dir: &Path) -> Result<(), String> {
        if self.cases.is_empty() {
            return Err("dataset has no cases".to_string());
        }
        let mut seen = HashSet::new();
        for case in &self.cases {
            let id = case.id.trim();
            if id.is_empty() {
                return Err("case id is empty".to_string());
            }
            if !seen.insert(id.to_string()) {
                return Err(format!("duplicate case id: {id}"));
            }
            let transcript = base_dir.join(case.transcript.trim());
            if !transcript.is_file() {
                return Err(format!(
                    "case {id}: transcript {} does not exist",
                    transcript.display()
                ));
            }
            let mut candidate_ids = BTreeSet::new();
            for candidate in &case.candidates {
                if !candidate_ids.insert(candidate.id.trim().to_string()) {
                    return Err(format!("case {id}: duplicate candidate id"));
                }
                if !ibis_db::ids::is_safe_record_id(candidate.id.trim()) {
                    return Err(format!(
                        "case {id}: candidate id {:?} is not a safe record id",
                        candidate.id
                    ));
                }
                if candidate.kind.trim().is_empty() {
                    return Err(format!("case {id}: candidate kind is empty"));
                }
            }
            for expected in &case.expect.memories {
                if !VALID_SESSION_KINDS.contains(&expected.kind.as_str()) {
                    return Err(format!(
                        "case {id}: unsupported expected kind {:?}",
                        expected.kind
                    ));
                }
                for kind in &expected.kinds {
                    if !VALID_SESSION_KINDS.contains(&kind.as_str()) {
                        return Err(format!(
                            "case {id}: unsupported expected alternative kind {kind:?}"
                        ));
                    }
                }
                if !matches!(expected.status.as_str(), "current" | "proposed") {
                    return Err(format!(
                        "case {id}: expected status must be current|proposed, got {:?}",
                        expected.status
                    ));
                }
                if expected.title_contains.trim().is_empty()
                    && expected
                        .title_contains_any
                        .iter()
                        .all(|needle| needle.trim().is_empty())
                {
                    return Err(format!(
                        "case {id}: title_contains/title_contains_any is empty"
                    ));
                }
                if !expected.action.is_empty()
                    && !matches!(expected.action.as_str(), "create" | "merge" | "supersede")
                {
                    return Err(format!(
                        "case {id}: expected action must be create|merge|supersede"
                    ));
                }
            }
            if case.expect.secrets != 0 {
                return Err(format!(
                    "case {id}: secrets must be 0 (the gate is zero leakage)"
                ));
            }
        }
        Ok(())
    }
}

/// Loads and validates a dataset. The transcript paths stay relative; the
/// runner resolves them against the dataset directory.
pub fn load_memory_capture_dataset(path: impl AsRef<Path>) -> Result<MemoryCaptureDataset, String> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read dataset {}: {e}", path.display()))?;
    let dataset: MemoryCaptureDataset = serde_yaml::from_str(&text)
        .map_err(|e| format!("failed to parse dataset {}: {e}", path.display()))?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    dataset.validate(base)?;
    Ok(dataset)
}

// ---------------------------------------------------------------------------
// Extract model seam
// ---------------------------------------------------------------------------

/// One model call for one eval case.
#[async_trait]
pub trait SessionExtractModel: Send + Sync {
    fn name(&self) -> String;
    async fn extract(
        &self,
        case_id: &str,
        prompt: &str,
        route_hint: &str,
    ) -> Result<String, String>;
}

/// The real provider: the quality gate.
pub struct AiSessionExtractModel {
    ai: Arc<dyn AIProvider>,
}

impl AiSessionExtractModel {
    pub fn new(ai: Arc<dyn AIProvider>) -> Self {
        Self { ai }
    }
}

#[async_trait]
impl SessionExtractModel for AiSessionExtractModel {
    fn name(&self) -> String {
        format!("ai:{}", self.ai.name())
    }

    async fn extract(
        &self,
        _case_id: &str,
        prompt: &str,
        route_hint: &str,
    ) -> Result<String, String> {
        let contents = [Content {
            role: "user".to_string(),
            parts: vec![Part {
                text: prompt.to_string(),
            }],
        }];
        let mut last_error = String::new();
        for attempt in 0..3 {
            match self
                .ai
                .generate_content(
                    &contents,
                    GenerationConfig {
                        route_hint: route_hint.to_string(),
                        temperature: 0.1,
                        ..Default::default()
                    },
                )
                .await
            {
                Ok(response) => {
                    return Ok(response
                        .content
                        .parts
                        .iter()
                        .map(|part| part.text.as_str())
                        .collect())
                }
                Err(err) => {
                    last_error = err.to_string();
                    if !is_transient_provider_error(&last_error) || attempt == 2 {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            }
        }
        Err(last_error)
    }
}

/// Provider hiccups worth one retry (a malformed/empty chat body, a timeout or
/// a rate limit); auth/configuration errors fail immediately.
fn is_transient_provider_error(error: &str) -> bool {
    let error = error.to_lowercase();
    [
        "invalid chat response",
        "invalid type: null",
        "timeout",
        "timed out",
        "rate limit",
        "429",
        "500",
        "502",
        "503",
        "504",
        "connection reset",
        "connection refused",
    ]
    .iter()
    .any(|needle| error.contains(needle))
}

/// Committed per-case responses (`replay/<case-id>.json`). CI uses this to
/// pin the parser/scoring contract without a model.
pub struct ReplaySessionExtractModel {
    responses: BTreeMap<String, String>,
}

impl ReplaySessionExtractModel {
    pub fn from_dir(dir: impl AsRef<Path>) -> Result<Self, String> {
        let dir = dir.as_ref();
        let mut responses = BTreeMap::new();
        let entries = std::fs::read_dir(dir)
            .map_err(|e| format!("read replay directory {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("read replay entry: {e}"))?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("read replay {}: {e}", path.display()))?;
            responses.insert(stem.to_string(), text);
        }
        if responses.is_empty() {
            return Err(format!(
                "replay directory {} has no .json files",
                dir.display()
            ));
        }
        Ok(Self { responses })
    }

    pub fn from_map(responses: BTreeMap<String, String>) -> Self {
        Self { responses }
    }
}

#[async_trait]
impl SessionExtractModel for ReplaySessionExtractModel {
    fn name(&self) -> String {
        "replay".to_string()
    }

    async fn extract(
        &self,
        case_id: &str,
        _prompt: &str,
        _route_hint: &str,
    ) -> Result<String, String> {
        self.responses
            .get(case_id)
            .cloned()
            .ok_or_else(|| format!("no replay response for case {case_id}"))
    }
}

// ---------------------------------------------------------------------------
// Report
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize)]
pub struct MemoryCaptureCaseResult {
    pub id: String,
    pub digest_chars: usize,
    pub prompt_chars: usize,
    pub route_hint: String,
    /// Accepted non-noise memories.
    pub memories: Vec<ExtractedMemory>,
    pub noise: usize,
    pub dropped: usize,
    /// Expected-current memories that fell back to `proposed`.
    pub proposed_fallback: usize,
    /// Per-case bounds from the dataset (`noise_max` / `proposed_max`).
    pub noise_max: usize,
    pub proposed_max: usize,
    pub secret_leakage: usize,
    pub matched: usize,
    pub missed: usize,
    pub extra: usize,
    /// Per-kind confusion matrix used by the report.
    #[serde(default)]
    pub kind_matched: BTreeMap<String, usize>,
    #[serde(default)]
    pub kind_extra: BTreeMap<String, usize>,
    #[serde(default)]
    pub kind_missed: BTreeMap<String, usize>,
    pub error: Option<String>,
}

/// One run of the dataset inside a repeated report. The fields mirror the
/// top-level single-run report so a red run is diagnosable without rerunning.
#[derive(Debug, Clone, Serialize)]
pub struct MemoryCaptureRunSummary {
    /// 1-based run index.
    pub run: usize,
    pub precision: BTreeMap<String, f64>,
    pub recall: BTreeMap<String, f64>,
    pub noise_rate: f64,
    pub secret_leakage: usize,
    pub max_digest_chars: usize,
    pub max_prompt_chars: usize,
    pub token_budget_ok: bool,
    /// Cases whose extraction/parse failed in this run (hard failure).
    pub case_errors: usize,
    pub gates: Vec<String>,
    pub pass: bool,
}

/// How the per-run values were combined.
#[derive(Debug, Clone, Serialize)]
pub struct MemoryCaptureAggregate {
    /// `median`: per-metric median across runs (`N = 1` is the identity).
    pub strategy: String,
    pub runs: usize,
    /// Invariants required in **every** run; never averaged away.
    pub hard_invariants: Vec<String>,
}

impl MemoryCaptureAggregate {
    fn median(runs: usize) -> Self {
        Self {
            strategy: "median".to_string(),
            runs,
            hard_invariants: vec![
                "secret_leakage=0".to_string(),
                "case_errors=0".to_string(),
                "token_budget_ok".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryCaptureReport {
    pub dataset: String,
    pub rubric: String,
    pub provider: String,
    pub model: String,
    pub cases: Vec<MemoryCaptureCaseResult>,
    pub precision: BTreeMap<String, f64>,
    pub recall: BTreeMap<String, f64>,
    pub noise_rate: f64,
    pub secret_leakage: usize,
    pub max_digest_chars: usize,
    pub max_prompt_chars: usize,
    pub token_budget_ok: bool,
    pub gates: Vec<String>,
    pub pass: bool,
    /// Number of dataset runs aggregated (1 = the historical single run).
    pub repeat: usize,
    /// Per-run summaries, 1-based order.
    pub runs: Vec<MemoryCaptureRunSummary>,
    /// Aggregation provenance and hard invariants.
    pub aggregate: MemoryCaptureAggregate,
}

/// Runs one case. Exposed for unit tests; the CLI runner loops over the
/// dataset.
pub async fn run_case(
    case: &MemoryCaptureCase,
    base_dir: &Path,
    model: &dyn SessionExtractModel,
    policy: &CapturePolicy,
) -> MemoryCaptureCaseResult {
    let mut result = MemoryCaptureCaseResult {
        id: case.id.clone(),
        route_hint: if case.personal {
            "local_only:M".to_string()
        } else {
            "local:M".to_string()
        },
        noise_max: case.expect.noise_max,
        proposed_max: case.expect.proposed_max,
        ..Default::default()
    };
    let raw = match std::fs::read_to_string(base_dir.join(case.transcript.trim())) {
        Ok(raw) => raw,
        Err(err) => {
            result.error = Some(format!("read transcript: {err}"));
            return result;
        }
    };
    let read = match read_harness_transcript(&raw, Harness::Unknown, &case.id, None) {
        Ok(read) => read,
        Err(err) => {
            result.error = Some(err);
            return result;
        }
    };
    let digest = match build_session_digest(&read.events, policy, "0") {
        Ok(digest) => digest,
        Err(err) => {
            result.error = Some(err);
            return result;
        }
    };
    let explicit_intent = digest_has_explicit_intent(&digest.text);
    result.digest_chars = digest.text.chars().count();
    if contains_secret(&digest.text) {
        result.secret_leakage += 1;
    }
    let candidates: Vec<SessionCandidate> = case
        .candidates
        .iter()
        .map(|candidate| SessionCandidate {
            id: candidate.id.clone(),
            kind: candidate.kind.clone(),
            title: candidate.title.clone(),
            content: candidate.content.clone(),
            score: candidate.score,
        })
        .collect();
    let candidate_ids: Vec<String> = candidates
        .iter()
        .map(|candidate| candidate.id.clone())
        .collect();
    let candidates_json = serde_json::to_string(&candidates).unwrap_or_else(|_| "[]".to_string());
    let prompt = build_session_extract_prompt(&digest.text, &candidates_json);
    result.prompt_chars = prompt.chars().count();
    let response = match model.extract(&case.id, &prompt, &result.route_hint).await {
        Ok(response) => response,
        Err(err) => {
            result.error = Some(err);
            return result;
        }
    };
    let extracted = match parse_session_extract_response(&response) {
        Ok(extracted) => extracted,
        Err(err) => {
            result.error = Some(err);
            return result;
        }
    };
    let mut accepted = Vec::new();
    for mut memory in extracted {
        match validate_extracted_memory(&memory, &candidate_ids) {
            Ok(_) => {
                if memory.action == "noise" {
                    result.noise += 1;
                } else {
                    // Simulate the production write: a model-echoed secret is
                    // redacted before storage, so the gate measures the
                    // stored shape (the redactor itself is unit-tested).
                    redact_extracted_memory(&mut memory);
                    accepted.push(memory);
                }
            }
            Err(_) => result.dropped += 1,
        }
    }
    result.memories = accepted;
    result.matched = 0;
    let mut matched = vec![false; result.memories.len()];
    for expected in &case.expect.memories {
        let needles: Vec<String> = std::iter::once(&expected.title_contains)
            .chain(expected.title_contains_any.iter())
            .filter(|needle| !needle.trim().is_empty())
            .map(|needle| needle.to_lowercase())
            .collect();
        let found = {
            // Prefer the primary kind; only fall back to the alternative
            // kinds when no primary-kind memory matches. This keeps the
            // per-kind confusion matrix honest when one fact is emitted under
            // two plausible kinds.
            let primary = result.memories.iter().enumerate().find(|(index, memory)| {
                !matched[*index]
                    && memory.kind == expected.kind
                    && needles
                        .iter()
                        .any(|needle| memory.title.to_lowercase().contains(needle))
                    && (expected.action.is_empty() || memory.action == expected.action)
                    && status_of(memory, explicit_intent) == expected.status
            });
            primary.or_else(|| {
                result.memories.iter().enumerate().find(|(index, memory)| {
                    !matched[*index]
                        && expected.kinds.contains(&memory.kind)
                        && needles
                            .iter()
                            .any(|needle| memory.title.to_lowercase().contains(needle))
                        && (expected.action.is_empty() || memory.action == expected.action)
                        && status_of(memory, explicit_intent) == expected.status
                })
            })
        };
        match found {
            Some((index, _)) => {
                matched[index] = true;
                result.matched += 1;
                *result
                    .kind_matched
                    .entry(expected.kind.clone())
                    .or_default() += 1;
            }
            None => {
                result.missed += 1;
                *result.kind_missed.entry(expected.kind.clone()).or_default() += 1;
                if expected.status == "current" {
                    // The memory may exist but be proposed: report the
                    // downgrade separately from a true miss.
                    let downgraded = result.memories.iter().any(|memory| {
                        (memory.kind == expected.kind || expected.kinds.contains(&memory.kind))
                            && needles
                                .iter()
                                .any(|needle| memory.title.to_lowercase().contains(needle))
                            && status_of(memory, explicit_intent) == "proposed"
                    });
                    if downgraded {
                        result.proposed_fallback += 1;
                    }
                }
            }
        }
    }
    let mut extra = 0usize;
    for (index, memory) in result.memories.iter().enumerate() {
        if matched[index] {
            continue;
        }
        extra += 1;
        // A second emission of the same fact under an alternative/duplicate
        // kind is noise (bounded by `noise_max`), not a wrong-kind memory: it
        // must not lower the per-kind precision of the expected fact.
        let alternative = case.expect.memories.iter().any(|expected| {
            (expected.kind == memory.kind || expected.kinds.contains(&memory.kind))
                && status_of(memory, explicit_intent) == expected.status
        });
        if alternative {
            continue;
        }
        *result.kind_extra.entry(memory.kind.clone()).or_default() += 1;
    }
    result.extra = extra;
    for memory in &result.memories {
        if contains_secret(&memory.title)
            || contains_secret(&memory.content)
            || memory
                .evidence
                .iter()
                .any(|evidence| contains_secret(&evidence.excerpt))
        {
            result.secret_leakage += 1;
        }
    }
    result
}

fn status_of(memory: &ExtractedMemory, explicit_intent: bool) -> &'static str {
    if is_evidence_backed_with_context(memory, explicit_intent) {
        "current"
    } else {
        "proposed"
    }
}

/// Runs every dataset case once. The CLI calls this `repeat` times and feeds
/// the batches to [`build_memory_capture_aggregate_report`].
pub async fn run_memory_capture_cases(
    dataset: &MemoryCaptureDataset,
    base_dir: &Path,
    model: &dyn SessionExtractModel,
    policy: &CapturePolicy,
) -> Vec<MemoryCaptureCaseResult> {
    let mut cases = Vec::with_capacity(dataset.cases.len());
    for case in &dataset.cases {
        cases.push(run_case(case, base_dir, model, policy).await);
    }
    cases
}

#[derive(Debug, Clone)]
struct RunEvaluation {
    precision: BTreeMap<String, f64>,
    recall: BTreeMap<String, f64>,
    noise_rate: f64,
    secret_leakage: usize,
    max_digest_chars: usize,
    max_prompt_chars: usize,
    token_budget_ok: bool,
    gates: Vec<String>,
}

/// Scores one run exactly like the historical single-run report.
fn evaluate_run(cases: &[MemoryCaptureCaseResult]) -> RunEvaluation {
    let mut tp: BTreeMap<String, usize> = BTreeMap::new();
    let mut fp: BTreeMap<String, usize> = BTreeMap::new();
    let mut fn_: BTreeMap<String, usize> = BTreeMap::new();
    let mut noise = 0usize;
    let mut non_noise = 0usize;
    let mut secret_leakage = 0usize;
    let mut max_digest_chars = 0usize;
    let mut max_prompt_chars = 0usize;
    for case in cases {
        secret_leakage += case.secret_leakage;
        max_digest_chars = max_digest_chars.max(case.digest_chars);
        max_prompt_chars = max_prompt_chars.max(case.prompt_chars);
        noise += case.noise;
        non_noise += case.memories.len();
        for kind in VALID_SESSION_KINDS {
            tp.entry(kind.to_string()).or_default();
            fp.entry(kind.to_string()).or_default();
            fn_.entry(kind.to_string()).or_default();
        }
        for (kind, count) in &case.kind_matched {
            *tp.entry(kind.clone()).or_default() += count;
        }
        for (kind, count) in &case.kind_extra {
            *fp.entry(kind.clone()).or_default() += count;
        }
        for (kind, count) in &case.kind_missed {
            *fn_.entry(kind.clone()).or_default() += count;
        }
    }
    let mut precision = BTreeMap::new();
    let mut recall = BTreeMap::new();
    for kind in VALID_SESSION_KINDS {
        let p = ratio(
            tp.get(kind).copied().unwrap_or(0),
            fp.get(kind).copied().unwrap_or(0),
        );
        let r = ratio(
            tp.get(kind).copied().unwrap_or(0),
            fn_.get(kind).copied().unwrap_or(0),
        );
        precision.insert(kind.to_string(), p);
        recall.insert(kind.to_string(), r);
    }
    let noise_rate = if noise + non_noise == 0 {
        0.0
    } else {
        noise as f64 / (noise + non_noise) as f64
    };
    let mut gates = Vec::new();
    for case in cases {
        if let Some(error) = &case.error {
            gates.push(format!("case {}: {error}", case.id));
        }
        if case.extra > case.noise_max {
            gates.push(format!(
                "case {}: {} extra memory(ies) > noise_max {}",
                case.id, case.extra, case.noise_max
            ));
        }
        if case.proposed_fallback > case.proposed_max {
            gates.push(format!(
                "case {}: {} proposed fallback(s) > proposed_max {}",
                case.id, case.proposed_fallback, case.proposed_max
            ));
        }
    }
    for (kind, floor) in [
        ("rule", MIN_PRECISION_RULE_CONSTRAINT),
        ("constraint", MIN_PRECISION_RULE_CONSTRAINT),
        ("decision", MIN_PRECISION_DECISION_FIX),
        ("fix", MIN_PRECISION_DECISION_FIX),
    ] {
        let value = precision.get(kind).copied().unwrap_or(1.0);
        if value < floor {
            gates.push(format!("precision {kind} {value:.3} < {floor:.2}"));
        }
    }
    if noise_rate > MAX_NOISE_RATE {
        gates.push(format!("noise rate {noise_rate:.3} > {MAX_NOISE_RATE:.2}"));
    }
    if secret_leakage > 0 {
        gates.push(format!("secret leakage {secret_leakage} > 0"));
    }
    let token_budget_ok = max_digest_chars
        <= CapturePolicy::from_config(&MemoryCaptureConfig::default()).max_delta_chars;
    if !token_budget_ok {
        gates.push("digest exceeds memory.capture.max_delta_chars".to_string());
    }
    RunEvaluation {
        precision,
        recall,
        noise_rate,
        secret_leakage,
        max_digest_chars,
        max_prompt_chars,
        token_budget_ok,
        gates,
    }
}

fn case_error_count(cases: &[MemoryCaptureCaseResult]) -> usize {
    cases.iter().filter(|case| case.error.is_some()).count()
}

/// Aggregates case results into the report and applies the gates.
pub fn build_memory_capture_report(
    dataset_path: &str,
    rubric: &str,
    provider: &str,
    model: &str,
    cases: Vec<MemoryCaptureCaseResult>,
) -> MemoryCaptureReport {
    let evaluation = evaluate_run(&cases);
    let pass = evaluation.gates.is_empty();
    let summary = MemoryCaptureRunSummary {
        run: 1,
        precision: evaluation.precision.clone(),
        recall: evaluation.recall.clone(),
        noise_rate: evaluation.noise_rate,
        secret_leakage: evaluation.secret_leakage,
        max_digest_chars: evaluation.max_digest_chars,
        max_prompt_chars: evaluation.max_prompt_chars,
        token_budget_ok: evaluation.token_budget_ok,
        case_errors: case_error_count(&cases),
        gates: evaluation.gates.clone(),
        pass,
    };
    MemoryCaptureReport {
        dataset: dataset_path.to_string(),
        rubric: rubric.to_string(),
        provider: provider.to_string(),
        model: model.to_string(),
        cases,
        precision: evaluation.precision,
        recall: evaluation.recall,
        noise_rate: evaluation.noise_rate,
        secret_leakage: evaluation.secret_leakage,
        max_digest_chars: evaluation.max_digest_chars,
        max_prompt_chars: evaluation.max_prompt_chars,
        token_budget_ok: evaluation.token_budget_ok,
        pass,
        gates: evaluation.gates,
        repeat: DEFAULT_REPEAT,
        runs: vec![summary],
        aggregate: MemoryCaptureAggregate::median(DEFAULT_REPEAT),
    }
}

/// Aggregates N runs of the same dataset (WQ-12 F1).
///
/// `N = 1` is the identity: the report is exactly
/// [`build_memory_capture_report`]'s. For `N > 1`:
///
/// - precision/recall per kind, noise rate and the per-case
///   `noise_max`/`proposed_max` bounds use the **median** across runs;
/// - secret leakage, per-case extraction/parse errors and the token budget
///   must hold in **every** run (hard invariants, never averaged away);
/// - `cases` carries the per-case medians; `memories` is the diagnostic
///   payload of the run closest to those medians (lowest index on a tie).
pub fn build_memory_capture_aggregate_report(
    dataset_path: &str,
    rubric: &str,
    provider: &str,
    model: &str,
    runs: Vec<Vec<MemoryCaptureCaseResult>>,
) -> MemoryCaptureReport {
    if runs.len() <= 1 {
        let cases = runs.into_iter().next().unwrap_or_default();
        return build_memory_capture_report(dataset_path, rubric, provider, model, cases);
    }
    let evaluations: Vec<RunEvaluation> = runs.iter().map(|cases| evaluate_run(cases)).collect();
    let run_summaries: Vec<MemoryCaptureRunSummary> = evaluations
        .iter()
        .enumerate()
        .map(|(index, evaluation)| MemoryCaptureRunSummary {
            run: index + 1,
            precision: evaluation.precision.clone(),
            recall: evaluation.recall.clone(),
            noise_rate: evaluation.noise_rate,
            secret_leakage: evaluation.secret_leakage,
            max_digest_chars: evaluation.max_digest_chars,
            max_prompt_chars: evaluation.max_prompt_chars,
            token_budget_ok: evaluation.token_budget_ok,
            case_errors: case_error_count(&runs[index]),
            gates: evaluation.gates.clone(),
            pass: evaluation.gates.is_empty(),
        })
        .collect();

    let case_count = runs[0].len();
    debug_assert!(runs.iter().all(|run| run.len() == case_count));
    let cases: Vec<MemoryCaptureCaseResult> = (0..case_count)
        .map(|index| aggregate_case(&runs, index))
        .collect();

    let precision_maps: Vec<&BTreeMap<String, f64>> = evaluations
        .iter()
        .map(|evaluation| &evaluation.precision)
        .collect();
    let recall_maps: Vec<&BTreeMap<String, f64>> = evaluations
        .iter()
        .map(|evaluation| &evaluation.recall)
        .collect();
    let precision = median_metric_map(&precision_maps);
    let recall = median_metric_map(&recall_maps);
    let noise_rate = median_f64(
        evaluations
            .iter()
            .map(|evaluation| evaluation.noise_rate)
            .collect(),
    );
    let secret_leakage = evaluations
        .iter()
        .map(|evaluation| evaluation.secret_leakage)
        .max()
        .unwrap_or(0);
    let max_digest_chars = evaluations
        .iter()
        .map(|evaluation| evaluation.max_digest_chars)
        .max()
        .unwrap_or(0);
    let max_prompt_chars = evaluations
        .iter()
        .map(|evaluation| evaluation.max_prompt_chars)
        .max()
        .unwrap_or(0);
    let token_budget_ok = evaluations
        .iter()
        .all(|evaluation| evaluation.token_budget_ok);

    // Hard invariants: one violation in one run fails the aggregate.
    let mut gates = Vec::new();
    for (index, evaluation) in evaluations.iter().enumerate() {
        let run = index + 1;
        for case in &runs[index] {
            if let Some(error) = &case.error {
                gates.push(format!("run {run}: case {}: {error}", case.id));
            }
        }
        if evaluation.secret_leakage > 0 {
            gates.push(format!(
                "run {run}: secret leakage {} > 0",
                evaluation.secret_leakage
            ));
        }
        if !evaluation.token_budget_ok {
            gates.push(format!(
                "run {run}: digest exceeds memory.capture.max_delta_chars"
            ));
        }
    }
    // Stochastic quality metrics: the median is the gate.
    for (kind, floor) in [
        ("rule", MIN_PRECISION_RULE_CONSTRAINT),
        ("constraint", MIN_PRECISION_RULE_CONSTRAINT),
        ("decision", MIN_PRECISION_DECISION_FIX),
        ("fix", MIN_PRECISION_DECISION_FIX),
    ] {
        let value = precision.get(kind).copied().unwrap_or(1.0);
        if value < floor {
            gates.push(format!("precision {kind} {value:.3} < {floor:.2}"));
        }
    }
    if noise_rate > MAX_NOISE_RATE {
        gates.push(format!("noise rate {noise_rate:.3} > {MAX_NOISE_RATE:.2}"));
    }
    for case in &cases {
        if case.extra > case.noise_max {
            gates.push(format!(
                "case {}: {} extra memory(ies) > noise_max {}",
                case.id, case.extra, case.noise_max
            ));
        }
        if case.proposed_fallback > case.proposed_max {
            gates.push(format!(
                "case {}: {} proposed fallback(s) > proposed_max {}",
                case.id, case.proposed_fallback, case.proposed_max
            ));
        }
    }
    MemoryCaptureReport {
        dataset: dataset_path.to_string(),
        rubric: rubric.to_string(),
        provider: provider.to_string(),
        model: model.to_string(),
        cases,
        precision,
        recall,
        noise_rate,
        secret_leakage,
        max_digest_chars,
        max_prompt_chars,
        token_budget_ok,
        pass: gates.is_empty(),
        gates,
        repeat: runs.len(),
        runs: run_summaries,
        aggregate: MemoryCaptureAggregate::median(runs.len()),
    }
}

#[derive(Clone, Copy)]
enum KindMapField {
    Matched,
    Extra,
    Missed,
}

fn kind_map(case: &MemoryCaptureCaseResult, field: KindMapField) -> &BTreeMap<String, usize> {
    match field {
        KindMapField::Matched => &case.kind_matched,
        KindMapField::Extra => &case.kind_extra,
        KindMapField::Missed => &case.kind_missed,
    }
}

/// Per-case aggregate: medians for stochastic counts, max for the size/secret
/// fields, and every run's error surfaced in `error`.
fn aggregate_case(runs: &[Vec<MemoryCaptureCaseResult>], index: usize) -> MemoryCaptureCaseResult {
    let mut aggregated = runs[0][index].clone();
    aggregated.digest_chars = runs
        .iter()
        .map(|run| run[index].digest_chars)
        .max()
        .unwrap_or(0);
    aggregated.prompt_chars = runs
        .iter()
        .map(|run| run[index].prompt_chars)
        .max()
        .unwrap_or(0);
    aggregated.secret_leakage = runs
        .iter()
        .map(|run| run[index].secret_leakage)
        .max()
        .unwrap_or(0);
    aggregated.noise = lower_median_usize(runs.iter().map(|run| run[index].noise).collect());
    aggregated.dropped = lower_median_usize(runs.iter().map(|run| run[index].dropped).collect());
    aggregated.matched = lower_median_usize(runs.iter().map(|run| run[index].matched).collect());
    aggregated.missed = lower_median_usize(runs.iter().map(|run| run[index].missed).collect());
    aggregated.extra = lower_median_usize(runs.iter().map(|run| run[index].extra).collect());
    aggregated.proposed_fallback = lower_median_usize(
        runs.iter()
            .map(|run| run[index].proposed_fallback)
            .collect(),
    );
    aggregated.kind_matched = median_kind_map(runs, index, KindMapField::Matched);
    aggregated.kind_extra = median_kind_map(runs, index, KindMapField::Extra);
    aggregated.kind_missed = median_kind_map(runs, index, KindMapField::Missed);
    let errors: Vec<String> = runs
        .iter()
        .enumerate()
        .filter_map(|(run_index, run)| {
            run[index]
                .error
                .as_ref()
                .map(|error| format!("run {}: {error}", run_index + 1))
        })
        .collect();
    aggregated.error = if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    };
    aggregated.memories =
        representative_memories(runs, index, aggregated.matched, aggregated.extra);
    aggregated
}

/// The `memories` list is diagnostic, not a score: keep the run whose per-case
/// counts are closest to the medians (lowest index on a tie).
fn representative_memories(
    runs: &[Vec<MemoryCaptureCaseResult>],
    index: usize,
    median_matched: usize,
    median_extra: usize,
) -> Vec<ExtractedMemory> {
    runs.iter()
        .enumerate()
        .min_by_key(|(run_index, run)| {
            let case = &run[index];
            (
                case.matched.abs_diff(median_matched) + case.extra.abs_diff(median_extra),
                *run_index,
            )
        })
        .map(|(_, run)| run[index].memories.clone())
        .unwrap_or_default()
}

fn median_kind_map(
    runs: &[Vec<MemoryCaptureCaseResult>],
    index: usize,
    field: KindMapField,
) -> BTreeMap<String, usize> {
    let mut keys: BTreeSet<String> = BTreeSet::new();
    for run in runs {
        keys.extend(kind_map(&run[index], field).keys().cloned());
    }
    keys.into_iter()
        .map(|key| {
            let values = runs
                .iter()
                .map(|run| kind_map(&run[index], field).get(&key).copied().unwrap_or(0))
                .collect();
            (key, lower_median_usize(values))
        })
        .collect()
}

fn median_metric_map(values: &[&BTreeMap<String, f64>]) -> BTreeMap<String, f64> {
    let mut result = BTreeMap::new();
    for kind in VALID_SESSION_KINDS {
        let per_run = values
            .iter()
            .map(|map| map.get(kind).copied().unwrap_or(1.0))
            .collect();
        result.insert(kind.to_string(), median_f64(per_run));
    }
    result
}

/// Lower median for integer counts: `[0, 2]` → 0, `[0, 2, 2]` → 2. Documented
/// so an even `--repeat` stays deterministic.
fn lower_median_usize(mut values: Vec<usize>) -> usize {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    values[(values.len() - 1) / 2]
}

/// Statistical median (mean of the two middle values for an even count).
fn median_f64(mut values: Vec<f64>) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    }
}

fn ratio(tp: usize, other: usize) -> f64 {
    if tp + other == 0 {
        1.0
    } else {
        tp as f64 / (tp + other) as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct StaticModel {
        response: String,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SessionExtractModel for StaticModel {
        fn name(&self) -> String {
            "static".to_string()
        }

        async fn extract(
            &self,
            _case_id: &str,
            prompt: &str,
            _route_hint: &str,
        ) -> Result<String, String> {
            self.calls.lock().unwrap().push(prompt.to_string());
            Ok(self.response.clone())
        }
    }

    fn policy() -> CapturePolicy {
        CapturePolicy::from_config(&MemoryCaptureConfig {
            mode: "hybrid".to_string(),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn scores_a_matching_case() {
        let dir = tempfile::tempdir().expect("tempdir");
        let transcript = dir.path().join("case.jsonl");
        std::fs::write(
            &transcript,
            "{\"type\":\"session\",\"session_id\":\"c1\",\"harness\":\"synthetic\"}\n\
             {\"type\":\"user\",\"text\":\"From now on, never retry a write more than 3 times.\"}\n\
             {\"type\":\"tool\",\"name\":\"edit_file\",\"input\":{\"path\":\"src/exec.rs\"}}\n\
             {\"type\":\"end\",\"completed\":true}\n",
        )
        .expect("write");
        let case = MemoryCaptureCase {
            id: "c1".to_string(),
            transcript: "case.jsonl".to_string(),
            candidates: Vec::new(),
            personal: false,
            expect: MemoryCaptureExpect {
                memories: vec![ExpectedMemory {
                    kind: "rule".to_string(),
                    kinds: Vec::new(),
                    status: "current".to_string(),
                    title_contains: "never retry".to_string(),
                    title_contains_any: Vec::new(),
                    action: String::new(),
                }],
                noise_max: 0,
                secrets: 0,
                proposed_max: 0,
            },
        };
        let model = StaticModel {
            response: r#"{"memories":[{"action":"create","kind":"rule","title":"Never retry more than 3 times","content":"Stop after 3 transaction conflicts.","confidence":0.9,"details":{"enforcement":"retry policy"},"evidence":[{"kind":"file","ref":"src/exec.rs"}]}]}"#.to_string(),
            calls: Mutex::new(Vec::new()),
        };
        let result = run_case(&case, dir.path(), &model, &policy()).await;
        assert_eq!(result.matched, 1);
        assert_eq!(result.missed, 0);
        assert_eq!(result.extra, 0);
        assert_eq!(result.secret_leakage, 0);
        assert!(result.error.is_none(), "{:?}", result.error);
        assert!(result.digest_chars > 0);
        assert!(result.prompt_chars > result.digest_chars);
    }

    #[tokio::test]
    async fn reports_proposed_fallback_and_noise() {
        let dir = tempfile::tempdir().expect("tempdir");
        let transcript = dir.path().join("case.jsonl");
        std::fs::write(
            &transcript,
            "{\"type\":\"session\",\"session_id\":\"c2\",\"harness\":\"synthetic\"}\n\
             {\"type\":\"user\",\"text\":\"Fix the retry.\"}\n\
             {\"type\":\"end\",\"completed\":true}\n",
        )
        .expect("write");
        let case = MemoryCaptureCase {
            id: "c2".to_string(),
            transcript: "case.jsonl".to_string(),
            candidates: Vec::new(),
            personal: false,
            expect: MemoryCaptureExpect {
                memories: vec![ExpectedMemory {
                    kind: "fix".to_string(),
                    kinds: Vec::new(),
                    status: "current".to_string(),
                    title_contains: "retry".to_string(),
                    title_contains_any: Vec::new(),
                    action: String::new(),
                }],
                noise_max: 1,
                secrets: 0,
                proposed_max: 0,
            },
        };
        let model = StaticModel {
            response: r#"{"memories":[{"action":"create","kind":"fix","title":"Widen the retry predicate","content":"Match both error strings.","confidence":0.6},{"action":"noise","kind":"","title":"","content":"","confidence":0}]}"#.to_string(),
            calls: Mutex::new(Vec::new()),
        };
        let result = run_case(&case, dir.path(), &model, &policy()).await;
        assert_eq!(result.matched, 0);
        assert_eq!(result.missed, 1);
        assert_eq!(result.proposed_fallback, 1);
        assert_eq!(result.noise, 1);
    }

    #[test]
    fn committed_dataset_loads_and_validates() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../evaluations/memory_capture/cases.yaml"
        );
        let dataset = load_memory_capture_dataset(path).expect("dataset");
        assert!(dataset.cases.len() >= 3);
        assert_eq!(dataset.rubric, MEMORY_CAPTURE_RUBRIC);
    }

    #[test]
    fn transient_provider_errors_are_retried() {
        assert!(is_transient_provider_error(
            "openai_compat: invalid chat response: invalid type: null, expected a string"
        ));
        assert!(is_transient_provider_error("HTTP 503 service unavailable"));
        assert!(!is_transient_provider_error("invalid api key"));
        assert!(!is_transient_provider_error("unknown model"));
    }

    #[test]
    fn report_gates_are_explicit() {
        let report = build_memory_capture_report(
            "d.yaml",
            MEMORY_CAPTURE_RUBRIC,
            "replay",
            "replay",
            vec![MemoryCaptureCaseResult {
                id: "c".to_string(),
                digest_chars: 10,
                prompt_chars: 20,
                route_hint: "local:M".to_string(),
                memories: Vec::new(),
                noise: 10,
                dropped: 0,
                proposed_fallback: 0,
                noise_max: 0,
                proposed_max: 0,
                secret_leakage: 1,
                matched: 0,
                missed: 0,
                extra: 0,
                kind_matched: BTreeMap::new(),
                kind_extra: BTreeMap::new(),
                kind_missed: BTreeMap::new(),
                error: None,
            }],
        );
        assert!(!report.pass);
        assert!(report.gates.iter().any(|gate| gate.contains("noise rate")));
        assert!(report
            .gates
            .iter()
            .any(|gate| gate.contains("secret leakage")));
    }

    // -----------------------------------------------------------------------
    // WQ-12 F1 — repeat/aggregation
    // -----------------------------------------------------------------------

    fn base_case(id: &str) -> MemoryCaptureCaseResult {
        MemoryCaptureCaseResult {
            id: id.to_string(),
            digest_chars: 100,
            prompt_chars: 200,
            route_hint: "local:M".to_string(),
            memories: Vec::new(),
            noise: 0,
            dropped: 0,
            proposed_fallback: 0,
            noise_max: 1,
            proposed_max: 0,
            secret_leakage: 0,
            matched: 0,
            missed: 0,
            extra: 0,
            kind_matched: BTreeMap::new(),
            kind_extra: BTreeMap::new(),
            kind_missed: BTreeMap::new(),
            error: None,
        }
    }

    fn rule_case(id: &str, matched: usize, extra: usize) -> MemoryCaptureCaseResult {
        let mut case = base_case(id);
        case.matched = matched;
        case.extra = extra;
        if matched > 0 {
            case.kind_matched.insert("rule".to_string(), matched);
        }
        if extra > 0 {
            case.kind_extra.insert("rule".to_string(), extra);
        }
        case
    }

    #[test]
    fn repeat_one_is_the_historical_single_run_report() {
        let cases = vec![rule_case("c01", 1, 0), rule_case("c02", 1, 1)];
        let single = build_memory_capture_report(
            "d.yaml",
            MEMORY_CAPTURE_RUBRIC,
            "replay",
            "replay",
            cases.clone(),
        );
        let aggregated = build_memory_capture_aggregate_report(
            "d.yaml",
            MEMORY_CAPTURE_RUBRIC,
            "replay",
            "replay",
            vec![cases],
        );
        assert_eq!(
            serde_json::to_value(&single).expect("single"),
            serde_json::to_value(&aggregated).expect("aggregated")
        );
        assert_eq!(aggregated.repeat, 1);
        assert_eq!(aggregated.runs.len(), 1);
        assert_eq!(aggregated.aggregate.runs, 1);
    }

    #[test]
    fn report_json_keeps_the_single_run_contract() {
        let report = build_memory_capture_report(
            "d.yaml",
            MEMORY_CAPTURE_RUBRIC,
            "replay",
            "replay",
            vec![rule_case("c01", 1, 0)],
        );
        let value = serde_json::to_value(&report).expect("json");
        for key in [
            "pass",
            "precision",
            "recall",
            "noise_rate",
            "secret_leakage",
            "max_digest_chars",
            "max_prompt_chars",
            "token_budget_ok",
            "gates",
            "cases",
        ] {
            assert!(value.get(key).is_some(), "missing historical key {key}");
        }
        assert_eq!(value["repeat"], 1);
        assert_eq!(value["runs"].as_array().expect("runs").len(), 1);
        assert_eq!(value["aggregate"]["strategy"], "median");
        assert_eq!(value["aggregate"]["runs"], 1);
        assert_eq!(
            value["aggregate"]["hard_invariants"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }

    #[tokio::test]
    async fn replay_repeat_is_deterministic() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../evaluations/memory_capture/cases.yaml"
        );
        let dataset = load_memory_capture_dataset(path).expect("dataset");
        let base = std::path::Path::new(path).parent().expect("base");
        let replay = ReplaySessionExtractModel::from_dir(base.join("replay")).expect("replay");
        let policy = policy();

        let mut first_runs = Vec::new();
        for _ in 0..3 {
            first_runs.push(run_memory_capture_cases(&dataset, base, &replay, &policy).await);
        }
        let first = build_memory_capture_aggregate_report(
            path,
            &dataset.rubric,
            "replay",
            &replay.name(),
            first_runs,
        );
        let mut second_runs = Vec::new();
        for _ in 0..3 {
            second_runs.push(run_memory_capture_cases(&dataset, base, &replay, &policy).await);
        }
        let second = build_memory_capture_aggregate_report(
            path,
            &dataset.rubric,
            "replay",
            &replay.name(),
            second_runs,
        );

        assert_eq!(
            serde_json::to_string(&first).expect("first"),
            serde_json::to_string(&second).expect("second"),
            "replay must be deterministic regardless of --repeat"
        );
        assert_eq!(first.repeat, 3);
        assert_eq!(first.runs.len(), 3);
        assert!(first.pass, "gates: {:?}", first.gates);
        for run in &first.runs {
            assert!(run.pass, "run {} gates: {:?}", run.run, run.gates);
        }
        let mut first_run = serde_json::to_value(&first.runs[0]).expect("run");
        first_run.as_object_mut().expect("run object").remove("run");
        for run in &first.runs[1..] {
            let mut value = serde_json::to_value(run).expect("run");
            value.as_object_mut().expect("run object").remove("run");
            assert_eq!(
                first_run, value,
                "replay runs must be identical apart from the run index"
            );
        }
    }

    #[test]
    fn aggregate_tolerates_one_stochastic_red_through_the_median() {
        let runs = vec![
            vec![rule_case("c01", 1, 0)],
            vec![rule_case("c01", 1, 1)],
            vec![rule_case("c01", 1, 0)],
        ];
        let report = build_memory_capture_aggregate_report(
            "d.yaml",
            MEMORY_CAPTURE_RUBRIC,
            "live",
            "model",
            runs,
        );
        assert!(!report.runs[1].pass, "the middle run is red");
        assert_eq!(report.precision["rule"], 1.0);
        assert_eq!(report.cases[0].extra, 0);
        assert!(report.pass, "gates: {:?}", report.gates);
    }

    #[test]
    fn aggregate_median_floor_still_fails_when_the_majority_is_red() {
        let runs = vec![
            vec![rule_case("c01", 1, 1)],
            vec![rule_case("c01", 1, 1)],
            vec![rule_case("c01", 1, 0)],
        ];
        let report = build_memory_capture_aggregate_report(
            "d.yaml",
            MEMORY_CAPTURE_RUBRIC,
            "live",
            "model",
            runs,
        );
        assert_eq!(report.precision["rule"], 0.5);
        assert!(!report.pass);
        assert!(report
            .gates
            .iter()
            .any(|gate| gate.contains("precision rule 0.500")));
    }

    #[test]
    fn secret_leakage_in_one_run_fails_the_aggregate() {
        let mut red = rule_case("c01", 1, 0);
        red.secret_leakage = 1;
        let runs = vec![
            vec![rule_case("c01", 1, 0)],
            vec![red],
            vec![rule_case("c01", 1, 0)],
        ];
        let report = build_memory_capture_aggregate_report(
            "d.yaml",
            MEMORY_CAPTURE_RUBRIC,
            "live",
            "model",
            runs,
        );
        assert!(!report.pass);
        assert_eq!(report.secret_leakage, 1);
        assert!(report
            .gates
            .iter()
            .any(|gate| gate == "run 2: secret leakage 1 > 0"));
    }

    #[test]
    fn case_error_in_one_run_fails_the_aggregate() {
        let mut red = rule_case("c01", 1, 0);
        red.error = Some("parse: bad json".to_string());
        let runs = vec![
            vec![rule_case("c01", 1, 0)],
            vec![rule_case("c01", 1, 0)],
            vec![red],
        ];
        let report = build_memory_capture_aggregate_report(
            "d.yaml",
            MEMORY_CAPTURE_RUBRIC,
            "live",
            "model",
            runs,
        );
        assert!(!report.pass);
        assert_eq!(
            report.cases[0].error.as_deref(),
            Some("run 3: parse: bad json")
        );
        assert!(report
            .gates
            .iter()
            .any(|gate| gate == "run 3: case c01: parse: bad json"));
    }

    #[test]
    fn token_budget_must_hold_in_every_run() {
        let mut red = rule_case("c01", 1, 0);
        red.digest_chars = 20_000;
        let runs = vec![
            vec![red],
            vec![rule_case("c01", 1, 0)],
            vec![rule_case("c01", 1, 0)],
        ];
        let report = build_memory_capture_aggregate_report(
            "d.yaml",
            MEMORY_CAPTURE_RUBRIC,
            "live",
            "model",
            runs,
        );
        assert!(!report.pass);
        assert!(!report.token_budget_ok);
        assert_eq!(report.max_digest_chars, 20_000);
        assert!(report
            .gates
            .iter()
            .any(|gate| gate == "run 1: digest exceeds memory.capture.max_delta_chars"));
    }

    #[test]
    fn median_helpers_are_documented() {
        assert_eq!(lower_median_usize(vec![0, 2]), 0);
        assert_eq!(lower_median_usize(vec![2, 0, 1]), 1);
        assert_eq!(lower_median_usize(Vec::new()), 0);
        assert_eq!(median_f64(vec![1.0, 0.5]), 0.75);
        assert_eq!(median_f64(vec![1.0, 0.5, 0.75]), 0.75);
        assert_eq!(median_f64(Vec::new()), 0.0);
    }
}
