//! WQ-13 B5: the rename-continuation judgement (`continued` / `forked` /
//! `ambiguous`) — collectors, hard/advisory invariants and the deterministic
//! judge that abstains on every linked sighting.
//!
//! The domain never concludes a continuation by itself: machine evidence is
//! an observation, a live old remote forces a fork, and a linked sighting is
//! a `memory_reflect` task until a recorded resolution applies it.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{json, Value as JsonValue};
use sha2::{Digest, Sha256};

use ibis_ai::{AIProvider, Content, GenerationConfig};
use ibis_core::config::ContinuationResolve;
use ibis_db::executor::{Executor, Vars};
use ibis_db::ids::{format_record_id, is_safe_record_id, record_id_to_plain};
use ibis_db::value::{RecordId, Value};
use ibis_decide::{
    decide_with_provider, Brief, Confidence, DecisionDomain, DecisionOutcome, DecisionPolicy,
    Evidence, HardHit, Invariant, JudgeProvider, Judgement, ProviderError, ReversibleBy, Tension,
    Verdict,
};
use ibis_git::project::{collect_git_evidence, layout_from_paths, GitEvidence};
use ibis_search::rows;

use crate::tasks::{CreateOutcome, NewTask, TaskRunner};

use super::project::{confidence_name, observed_at};
use super::recorder::{decision_evidence_json, ContinuationRecorder};
/// What the old-remote probe observed. Only `Live` can fire the hard law.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OldRemoteReachability {
    Live,
    Dead,
    Unknown,
}

impl OldRemoteReachability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Dead => "dead",
            Self::Unknown => "unknown",
        }
    }
}

/// WQ-13 B5: the network probe seam. The production implementation shells out
/// to `git ls-remote`; tests inject a fake and label it as such.
#[async_trait]
pub trait OldRemoteProbe: Send + Sync {
    async fn probe(&self, remote: &str) -> OldRemoteReachability;
}

/// Production probe: `git ls-remote --exit-code https://<normalized>` with a
/// 2 s budget. Only a positive answer is `Live`; a network/DNS/repository
/// failure is `Dead`, and an authentication/permission failure is `Unknown`
/// (a private remote is not evidence that the old repo died).
pub struct GitOldRemoteProbe;

#[async_trait]
impl OldRemoteProbe for GitOldRemoteProbe {
    async fn probe(&self, remote: &str) -> OldRemoteReachability {
        let remote = remote.trim();
        if remote.is_empty() {
            return OldRemoteReachability::Unknown;
        }
        let url = format!("https://{remote}");
        let runner = ibis_git::GitRunner::anonymous();
        let args = ["ls-remote", "--exit-code", url.as_str()];
        let future = runner.run("", &args);
        match tokio::time::timeout(Duration::from_secs(2), future).await {
            Ok(Ok(_)) => OldRemoteReachability::Live,
            Ok(Err(error)) => classify_probe_error(&error.to_string()),
            Err(_) => OldRemoteReachability::Unknown,
        }
    }
}

fn classify_probe_error(message: &str) -> OldRemoteReachability {
    let lower = message.to_lowercase();
    if lower.contains("authentication")
        || lower.contains("permission denied")
        || lower.contains("could not read username")
        || lower.contains("terminal prompts disabled")
        || lower.contains("access denied")
    {
        // The remote exists but refuses us: cannot prove it died.
        return OldRemoteReachability::Unknown;
    }
    if lower.contains("could not resolve host")
        || lower.contains("connection refused")
        || lower.contains("does not appear to be a git repository")
        || lower.contains("repository not found")
        || lower.contains("not found")
    {
        return OldRemoteReachability::Dead;
    }
    OldRemoteReachability::Unknown
}

/// Test/diagnostic probe: never claims a remote is live.
pub struct NoProbe;

#[async_trait]
impl OldRemoteProbe for NoProbe {
    async fn probe(&self, _remote: &str) -> OldRemoteReachability {
        OldRemoteReachability::Unknown
    }
}

/// The overlap of the local ancestry OIDs with a candidate's stored commits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AncestryOverlap {
    pub shared: usize,
    pub local_total: usize,
    pub candidate_total: usize,
}

impl AncestryOverlap {
    pub fn compute(local: &[String], candidate: &[String]) -> Self {
        let local_set: std::collections::HashSet<&str> = local.iter().map(String::as_str).collect();
        let shared = candidate
            .iter()
            .filter(|hash| local_set.contains(hash.as_str()))
            .count();
        Self {
            shared,
            local_total: local.len(),
            candidate_total: candidate.len(),
        }
    }

    pub fn ratio(&self) -> f64 {
        if self.local_total == 0 {
            0.0
        } else {
            self.shared as f64 / self.local_total as f64
        }
    }
}

/// The overlap of the local file content hashes with a candidate's stored
/// `source_file.hash` values, plus both tree fingerprints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TreeOverlap {
    pub shared: usize,
    pub local_total: usize,
    pub candidate_total: usize,
    pub local_fingerprint: String,
    pub candidate_fingerprint: String,
}

impl TreeOverlap {
    pub fn compute(local: &[String], candidate: &[String]) -> Self {
        let local_set: std::collections::HashSet<&str> = local.iter().map(String::as_str).collect();
        let shared = candidate
            .iter()
            .filter(|hash| local_set.contains(hash.as_str()))
            .count();
        Self {
            shared,
            local_total: local.len(),
            candidate_total: candidate.len(),
            local_fingerprint: digest_hashes(local),
            candidate_fingerprint: digest_hashes(candidate),
        }
    }

    pub fn ratio(&self) -> f64 {
        if self.local_total == 0 {
            0.0
        } else {
            self.shared as f64 / self.local_total as f64
        }
    }
}

/// The module layout comparison (top-level dirs + extensions).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LayoutComparison {
    pub matches: bool,
    pub local_dirs: Vec<String>,
    pub stored_dirs: Vec<String>,
    pub local_extensions: Vec<String>,
    pub stored_extensions: Vec<String>,
}

impl LayoutComparison {
    pub fn compute(local: &GitEvidence, stored_paths: &[String]) -> Self {
        let (stored_dirs, stored_extensions) = layout_from_paths(stored_paths);
        let matches = !local.top_dirs.is_empty()
            && local.top_dirs == stored_dirs
            && local.extensions == stored_extensions;
        Self {
            matches,
            local_dirs: local.top_dirs.clone(),
            stored_dirs,
            local_extensions: local.extensions.clone(),
            stored_extensions,
        }
    }
}

fn digest_hashes(hashes: &[String]) -> String {
    let mut digest = Sha256::new();
    for hash in hashes {
        digest.update(hash.as_bytes());
        digest.update(b"\n");
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// One candidate repo for an unmatched remote, with the evidence collected
/// about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContinuationCandidate {
    pub repo_id: String,
    pub label: String,
    pub current_remote: String,
    pub remote_history: Vec<String>,
    pub old_remote: String,
    pub old_remote_reachability: OldRemoteReachability,
    pub ancestry: AncestryOverlap,
    pub tree: TreeOverlap,
    pub layout: LayoutComparison,
    pub remote_path_match: bool,
    pub declaration_match: bool,
}

impl ContinuationCandidate {
    /// The machine/declaration signals that link the sighting to this repo.
    pub fn positive_signals(&self) -> Vec<&'static str> {
        let mut signals = Vec::new();
        if self.remote_path_match {
            signals.push("remote_path");
        }
        if self.ancestry.shared > 0 {
            signals.push("ancestry");
        }
        if self.tree.shared > 0 {
            signals.push("tree_fingerprint");
        }
        if self.layout.matches {
            signals.push("module_layout");
        }
        if self.declaration_match {
            signals.push("declaration");
        }
        signals
    }
}

/// The brief input for one unmatched sighting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ContinuationFacts {
    /// The normalized new remote (or the label when there is no remote).
    pub subject: String,
    pub label: String,
    pub folder: String,
    pub remote: String,
    /// The repo id declared by `.ibis/identity.json`, when valid.
    pub declaration: Option<String>,
    /// Plausible candidates, best first.
    pub candidates: Vec<ContinuationCandidate>,
}

impl ContinuationFacts {
    pub fn primary_candidate(&self) -> Option<&ContinuationCandidate> {
        self.candidates.first()
    }

    /// The tension test: any positive link makes the case tense; no link at
    /// all is a new sighting (the pre-B5 mint).
    pub fn tension(&self) -> Tension {
        let linked: Vec<(&ContinuationCandidate, Vec<&'static str>)> = self
            .candidates
            .iter()
            .filter_map(|candidate| {
                let signals = candidate.positive_signals();
                (!signals.is_empty()).then_some((candidate, signals))
            })
            .collect();
        let Some((candidate, signals)) = linked.first() else {
            return Tension::Quiet;
        };
        Tension::Tense {
            reason: format!(
                "the remote `{}` is not in remote_history, but {} links it to `{}`; a \
                 continuation cannot be concluded without a recorded resolution",
                self.subject,
                signals.join(", "),
                candidate.repo_id
            ),
        }
    }

    fn machine_signals(&self) -> Option<String> {
        let candidate = self.primary_candidate()?;
        let signals = candidate.positive_signals();
        if signals.is_empty() {
            None
        } else {
            Some(signals.join(", "))
        }
    }
}

/// The continuation domain's conclusion. `Continued` is never produced by the
/// B5 judgement (only a recorded resolution applies it); it exists so a
/// hostile/future judgement can be pinned as overridden by the hard law.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ContinuationConclusion {
    NewSighting,
    Ambiguous { candidate: String },
    Forked { candidate: String },
    Continued { candidate: String },
}

impl ContinuationConclusion {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NewSighting => "new_sighting",
            Self::Ambiguous { .. } => "ambiguous",
            Self::Forked { .. } => "forked",
            Self::Continued { .. } => "continued",
        }
    }

    pub fn candidate(&self) -> Option<&str> {
        match self {
            Self::NewSighting => None,
            Self::Ambiguous { candidate }
            | Self::Forked { candidate }
            | Self::Continued { candidate } => Some(candidate),
        }
    }
}

/// The provider evidence recorded with an auto decision. A test fake labels
/// itself `provider: "fake-judge"`; production records the configured
/// provider/model, the token counts the provider reported and the reasoning
/// cost hint.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ContinuationJudgeRecord {
    pub provider: String,
    pub model: Option<String>,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub usd_per_mtok_in: Option<f64>,
    pub usd_per_mtok_out: Option<f64>,
    /// The provider call's estimated USD cost (the existing `usage_cost` with
    /// the reasoning hint; 0 for a free/fake provider).
    pub cost_usd: f64,
}

/// WQ-13 C5: the auto-mode continuation judge.
///
/// `JudgeProvider` is synchronous by contract (the engine is I/O-free) while
/// the AI call is asynchronous, so the resolver [`prepare`](Self::prepare)s
/// the judge first and then injects the resulting judge into the engine. The
/// sync trait view never fabricates a verdict: an unprepared `Ai` judge and a
/// failed/unparsable provider call are both `Unavailable`, so the policy falls
/// back to the task path.
#[derive(Clone)]
pub enum ContinuationJudge {
    /// Production: ask the configured AI provider.
    Ai(Arc<dyn AIProvider>),
    /// A judgement already produced (the resolver override / a labelled test
    /// fake).
    Decided {
        judgement: Judgement<ContinuationConclusion>,
        record: Option<ContinuationJudgeRecord>,
    },
    /// No provider (or a failed call): the policy falls back to the task.
    Unavailable { reason: String },
}

impl std::fmt::Debug for ContinuationJudge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ai(provider) => f.debug_tuple("Ai").field(&provider.name()).finish(),
            Self::Decided { judgement, record } => f
                .debug_struct("Decided")
                .field("judgement", judgement)
                .field("record", record)
                .finish(),
            Self::Unavailable { reason } => f
                .debug_struct("Unavailable")
                .field("reason", reason)
                .finish(),
        }
    }
}

impl ContinuationJudge {
    /// A precomputed judgement with no provider record (tests).
    pub fn decided(judgement: Judgement<ContinuationConclusion>) -> Self {
        Self::Decided {
            judgement,
            record: None,
        }
    }

    /// A precomputed judgement plus the provider evidence (a labelled fake).
    pub fn decided_with(
        judgement: Judgement<ContinuationConclusion>,
        record: ContinuationJudgeRecord,
    ) -> Self {
        Self::Decided {
            judgement,
            record: Some(record),
        }
    }

    /// No provider: the policy records the abstention instead of guessing.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
        }
    }

    /// The provider evidence to record, when a provider judged the brief.
    pub fn record(&self) -> Option<&ContinuationJudgeRecord> {
        match self {
            Self::Decided { record, .. } => record.as_ref(),
            _ => None,
        }
    }

    /// Resolves an `Ai` judge into a `Decided`/`Unavailable` one. The other
    /// variants are already prepared and are returned unchanged.
    pub async fn prepare(self, facts: &ContinuationFacts) -> Self {
        match self {
            Self::Ai(provider) => ask_continuation_judge(provider.as_ref(), facts).await,
            other => other,
        }
    }
}

impl JudgeProvider<ContinuationConclusion> for ContinuationJudge {
    fn judge(&self, _brief: &Brief) -> Result<Judgement<ContinuationConclusion>, ProviderError> {
        match self {
            Self::Decided { judgement, .. } => Ok(judgement.clone()),
            Self::Ai(_) => Err(ProviderError::Unavailable),
            Self::Unavailable { reason } => {
                tracing::debug!(
                    target: "repo_identity",
                    "continuation judge unavailable: {reason}"
                );
                Err(ProviderError::Unavailable)
            }
        }
    }
}

/// Asks the configured AI provider for the tense brief and parses the answer
/// into a judgement. Every failure is `Unavailable`: the policy tasks, never a
/// fabricated verdict.
async fn ask_continuation_judge(
    provider: &dyn AIProvider,
    facts: &ContinuationFacts,
) -> ContinuationJudge {
    let Some(candidate) = facts.primary_candidate() else {
        return ContinuationJudge::unavailable("no candidate repo for the tense brief");
    };
    let prompt = continuation_judge_prompt(facts);
    let config = GenerationConfig {
        temperature: 0.0,
        max_output_tokens: 700,
        route_hint: "quality".to_string(),
        ..Default::default()
    };
    let reply = match provider
        .generate_content(&[Content::text(prompt)], config)
        .await
    {
        Ok(reply) => reply,
        Err(error) => {
            tracing::warn!(
                target: "repo_identity",
                event = "identity_continuation_judge_failed",
                "continuation judge provider failed: {error}; the sighting tasks instead"
            );
            return ContinuationJudge::unavailable(format!("provider failed: {error}"));
        }
    };
    let text = reply.content.joined_text();
    let judgement = match parse_continuation_judgement(&text, &candidate.repo_id) {
        Ok(judgement) => judgement,
        Err(error) => {
            tracing::warn!(
                target: "repo_identity",
                event = "identity_continuation_judge_failed",
                "continuation judge reply rejected: {error}; the sighting tasks instead"
            );
            return ContinuationJudge::unavailable(error);
        }
    };
    let usage = reply.usage_metadata.unwrap_or_default();
    let cost = provider.reasoning_cost_hint();
    let cost_usd = ibis_ai::usage_cost(
        usage.prompt_token_count.max(0) as u64,
        usage.candidates_token_count.max(0) as u64,
        cost.as_ref(),
    );
    ContinuationJudge::decided_with(
        judgement,
        ContinuationJudgeRecord {
            provider: provider.name().to_string(),
            model: provider.model().map(str::to_string),
            prompt_tokens: usage.prompt_token_count,
            completion_tokens: usage.candidates_token_count,
            usd_per_mtok_in: cost.map(|cost| cost.usd_per_mtok_in),
            usd_per_mtok_out: cost.map(|cost| cost.usd_per_mtok_out),
            cost_usd,
        },
    )
}

/// The tense brief the judge receives: remote history, ancestry, tree
/// fingerprint, module layout, old-remote reachability and declaration.
fn continuation_judge_prompt(facts: &ContinuationFacts) -> String {
    let candidates: Vec<JsonValue> = facts
        .candidates
        .iter()
        .map(|candidate| {
            json!({
                "repo_id": candidate.repo_id,
                "label": candidate.label,
                "current_remote": candidate.current_remote,
                "remote_history": candidate.remote_history,
                "old_remote": candidate.old_remote,
                "old_remote_reachability": candidate.old_remote_reachability.as_str(),
                "ancestry": {
                    "shared": candidate.ancestry.shared,
                    "local_total": candidate.ancestry.local_total,
                    "candidate_total": candidate.ancestry.candidate_total,
                    "ratio": candidate.ancestry.ratio(),
                },
                "tree": {
                    "shared": candidate.tree.shared,
                    "local_total": candidate.tree.local_total,
                    "candidate_total": candidate.tree.candidate_total,
                    "ratio": candidate.tree.ratio(),
                    "local_fingerprint": candidate.tree.local_fingerprint,
                    "candidate_fingerprint": candidate.tree.candidate_fingerprint,
                },
                "module_layout": {
                    "matches": candidate.layout.matches,
                    "local_dirs": candidate.layout.local_dirs,
                    "stored_dirs": candidate.layout.stored_dirs,
                    "local_extensions": candidate.layout.local_extensions,
                    "stored_extensions": candidate.layout.stored_extensions,
                },
                "remote_path_match": candidate.remote_path_match,
                "declaration_match": candidate.declaration_match,
            })
        })
        .collect();
    let payload = json!({
        "subject": facts.subject,
        "label": facts.label,
        "folder": facts.folder,
        "new_remote": facts.remote,
        "declaration": facts.declaration,
        "candidates": candidates,
    });
    format!(
        "You are the continuation judge for repository identity. A repository sighting has a \
         remote that is not in any known repo's remote_history, but some evidence links it to a \
         known repo. Decide one of:\n\
         - continued: the sighting is the same repository (a rename/move); its history/tree/layout \
           continue the known repo and the old remote is dead or unreachable.\n\
         - forked: the sighting is a fork/copy of the known repo (a different lineage, or the old \
           remote is still live).\n\
         - ambiguous: the evidence is insufficient for a recorded decision.\n\
         A live old remote is never a continuation. Machine evidence alone is not a recorded \
         declaration. Answer with one JSON object and nothing else:\n\
         {{\"conclusion\":\"continued|forked|ambiguous\",\"confidence\":\"certain|probable|uncertain\",\
         \"rationale\":\"cite the remote history, ancestry, tree, layout, old-remote reachability and \
         declaration\",\"reversible_by\":\"the action that undoes this decision\"}}\n\n\
         Facts (JSON):\n{}",
        serde_json::to_string_pretty(&payload).unwrap_or_default()
    )
}

/// Parses the single JSON object the provider is asked for. A missing/empty
/// rationale, an unknown conclusion or malformed JSON is an error (the caller
/// turns it into `Unavailable`).
fn parse_continuation_judgement(
    text: &str,
    candidate: &str,
) -> Result<Judgement<ContinuationConclusion>, String> {
    let start = text
        .find('{')
        .ok_or_else(|| "the reply has no JSON object".to_string())?;
    let end = text
        .rfind('}')
        .ok_or_else(|| "the reply has no JSON object".to_string())?;
    if end < start {
        return Err("the reply JSON object is malformed".to_string());
    }
    let parsed: JsonValue = serde_json::from_str(&text[start..=end])
        .map_err(|error| format!("the reply is not JSON: {error}"))?;
    let conclusion = match parsed
        .get("conclusion")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "continued" => ContinuationConclusion::Continued {
            candidate: candidate.to_string(),
        },
        "forked" => ContinuationConclusion::Forked {
            candidate: candidate.to_string(),
        },
        "ambiguous" => ContinuationConclusion::Ambiguous {
            candidate: candidate.to_string(),
        },
        other => return Err(format!("unknown conclusion {other:?}")),
    };
    let rationale = parsed
        .get("rationale")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if rationale.is_empty() {
        return Err("the judgement rationale is empty".to_string());
    }
    let confidence = match parsed
        .get("confidence")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "certain" => Confidence::Certain,
        "probable" => Confidence::Probable,
        _ => Confidence::Uncertain,
    };
    let reversible_by = parsed
        .get("reversible_by")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ReversibleBy::action)
        .unwrap_or_else(|| default_reversible_by(&conclusion));
    Ok(Judgement {
        conclusion,
        confidence,
        rationale,
        reversible_by,
    })
}

fn default_reversible_by(conclusion: &ContinuationConclusion) -> ReversibleBy {
    match conclusion {
        ContinuationConclusion::Continued { .. } => {
            ReversibleBy::action("ibis identity undo --decision <task-id> --reason <text>")
        }
        ContinuationConclusion::Forked { .. } => ReversibleBy::action(
            "the fork edge is permanent (D5); a later scope can link the repos, never fuse them",
        ),
        ContinuationConclusion::Ambiguous { .. } | ContinuationConclusion::NewSighting => {
            ReversibleBy::action(
                "resolve the queued identity task with `ibis identity resolve --task <id> \
                 --outcome continued|forked --reason <text>`",
            )
        }
    }
}

/// The identity continuation domain: collectors + laws + a judgement that
/// abstains on every linked sighting.
pub struct ContinuationDomain {
    facts: ContinuationFacts,
    invariants: Vec<Invariant<ContinuationConclusion>>,
}

impl ContinuationDomain {
    pub fn new(facts: ContinuationFacts) -> Self {
        Self {
            facts,
            invariants: vec![
                Invariant::hard(
                    "live_old_remote_is_a_fork",
                    "a live old remote is a fork, never a continuation, however similar",
                    live_old_remote_is_a_fork,
                ),
                Invariant::advisory(
                    "no_single_source_concludes_continuation",
                    "machine evidence alone never concludes a continuation; a recorded, \
                     reversible resolution is required",
                    no_single_source_concludes_continuation,
                ),
            ],
        }
    }

    pub fn facts(&self) -> &ContinuationFacts {
        &self.facts
    }

    /// True when any declared **hard** law fires on the brief. The engine
    /// still applies the laws; this is the pre-check the auto policy uses so
    /// the provider is never consulted before a law (and never on a quiet
    /// brief). It iterates the domain's own invariants, so a new law cannot
    /// drift out of the pre-check.
    pub fn hard_law_fires(&self, brief: &Brief) -> bool {
        self.invariants
            .iter()
            .any(|invariant| match &invariant.kind {
                ibis_decide::InvariantKind::Hard(check) => check(brief).is_some(),
                ibis_decide::InvariantKind::Advisory(_) => false,
            })
    }
}

impl DecisionDomain for ContinuationDomain {
    type Conclusion = ContinuationConclusion;

    fn collect(&self) -> Brief {
        let observed_at = observed_at();
        let facts = &self.facts;
        let mut evidence = vec![
            Evidence::fact("new_remote", "sighting", observed_at, facts.remote.as_str()),
            Evidence::fact("label", "config", observed_at, facts.label.as_str()),
            Evidence::fact("folder", "config", observed_at, facts.folder.as_str()),
            Evidence::fact(
                "declaration",
                "identity_file",
                observed_at,
                facts.declaration.as_deref().unwrap_or("none"),
            ),
        ];
        if let Some(signals) = facts.machine_signals() {
            evidence.push(Evidence::fact(
                "machine_signals",
                "collectors",
                observed_at,
                signals,
            ));
        }
        for candidate in &facts.candidates {
            let prefix = format!("candidate:{}:", candidate.repo_id);
            evidence.push(Evidence::fact(
                format!("{prefix}id"),
                "store",
                observed_at,
                candidate.repo_id.as_str(),
            ));
            evidence.push(Evidence::fact(
                format!("{prefix}label"),
                "store",
                observed_at,
                candidate.label.as_str(),
            ));
            evidence.push(Evidence::fact(
                format!("{prefix}current_remote"),
                "store",
                observed_at,
                candidate.current_remote.as_str(),
            ));
            evidence.push(Evidence::fact(
                format!("{prefix}remote_history"),
                "store",
                observed_at,
                candidate.remote_history.join(", "),
            ));
            evidence.push(Evidence::fact(
                format!("{prefix}old_remote"),
                "store",
                observed_at,
                candidate.old_remote.as_str(),
            ));
            evidence.push(Evidence::fact(
                format!("{prefix}old_remote_reachability"),
                "probe",
                observed_at,
                candidate.old_remote_reachability.as_str(),
            ));
            evidence.push(Evidence::score(
                format!("{prefix}ancestry_overlap"),
                "store+git",
                observed_at,
                candidate.ancestry.ratio(),
                "shared commit OIDs / local commit OIDs",
            ));
            evidence.push(Evidence::fact(
                format!("{prefix}ancestry_counts"),
                "store+git",
                observed_at,
                format!(
                    "shared={} local={} candidate={}",
                    candidate.ancestry.shared,
                    candidate.ancestry.local_total,
                    candidate.ancestry.candidate_total
                ),
            ));
            evidence.push(Evidence::score(
                format!("{prefix}tree_fingerprint"),
                "store+git",
                observed_at,
                candidate.tree.ratio(),
                "shared SHA-256 content hashes / local tracked files",
            ));
            evidence.push(Evidence::fact(
                format!("{prefix}tree_counts"),
                "store+git",
                observed_at,
                format!(
                    "shared={} local={} candidate={} local_digest={} candidate_digest={}",
                    candidate.tree.shared,
                    candidate.tree.local_total,
                    candidate.tree.candidate_total,
                    candidate.tree.local_fingerprint,
                    candidate.tree.candidate_fingerprint
                ),
            ));
            evidence.push(Evidence::fact(
                format!("{prefix}module_layout"),
                "store+git",
                observed_at,
                format!(
                    "match={} local_dirs={:?} stored_dirs={:?} local_ext={:?} stored_ext={:?}",
                    candidate.layout.matches,
                    candidate.layout.local_dirs,
                    candidate.layout.stored_dirs,
                    candidate.layout.local_extensions,
                    candidate.layout.stored_extensions
                ),
            ));
            evidence.push(Evidence::fact(
                format!("{prefix}remote_path_match"),
                "collectors",
                observed_at,
                candidate.remote_path_match.to_string(),
            ));
            evidence.push(Evidence::fact(
                format!("{prefix}declaration_match"),
                "identity_file",
                observed_at,
                candidate.declaration_match.to_string(),
            ));
            if candidate.old_remote_reachability == OldRemoteReachability::Live {
                evidence.push(Evidence::fact(
                    "live_old_remote",
                    "probe",
                    observed_at,
                    format!("{}|{}", candidate.repo_id, candidate.old_remote),
                ));
            }
        }
        if let Some(candidate) = facts.primary_candidate() {
            evidence.push(Evidence::fact(
                "declaration_match",
                "identity_file",
                observed_at,
                candidate.declaration_match.to_string(),
            ));
        }
        Brief::new(facts.subject.clone(), evidence, facts.tension())
    }

    fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
        &self.invariants
    }

    fn judge(&self, brief: &Brief) -> Judgement<Self::Conclusion> {
        if brief.tension.is_tense() {
            let candidate = self
                .facts
                .primary_candidate()
                .map(|candidate| candidate.repo_id.clone())
                .unwrap_or_default();
            let signals = self
                .facts
                .machine_signals()
                .unwrap_or_else(|| "no machine signal".to_string());
            return Judgement {
                conclusion: ContinuationConclusion::Ambiguous { candidate },
                confidence: Confidence::Uncertain,
                rationale: format!(
                    "the sighting is linked to a known repo by {signals}, but no recorded \
                     declaration matches and machine evidence alone never concludes a \
                     continuation; resolve the queued task with `ibis identity resolve`"
                ),
                reversible_by: ReversibleBy::action(
                    "resolve the queued identity task with `ibis identity resolve --task <id> \
                     --outcome continued|forked --reason <text>`",
                ),
            };
        }
        Judgement {
            conclusion: ContinuationConclusion::NewSighting,
            confidence: Confidence::Probable,
            rationale: "no candidate evidence links this sighting to a known repo; it is a \
                        new sighting and is minted as such"
                .to_string(),
            reversible_by: ReversibleBy::None,
        }
    }
}

/// The law: a live old remote is a fork, never a continuation.
fn live_old_remote_is_a_fork(brief: &Brief) -> Option<HardHit<ContinuationConclusion>> {
    let hit = brief.fact("live_old_remote")?;
    let (candidate, remote) = hit.split_once('|').unwrap_or((hit, ""));
    Some(HardHit {
        detail: format!(
            "the old remote `{remote}` of `{candidate}` is still live; a live old remote is a \
             fork, never a continuation"
        ),
        conclusion: ContinuationConclusion::Forked {
            candidate: candidate.to_string(),
        },
        reversible_by: ReversibleBy::action(
            "the fork edge is permanent (D5); a later scope can link the repos, never fuse them",
        ),
    })
}

/// The advisory: machine evidence alone never concludes a continuation.
fn no_single_source_concludes_continuation(brief: &Brief) -> Vec<String> {
    let Some(signals) = brief.fact("machine_signals") else {
        return Vec::new();
    };
    if brief.fact("declaration_match") == Some("true") {
        return Vec::new();
    }
    vec![format!(
        "machine evidence ({signals}) supports a continuation but no recorded declaration \
         matched; a recorded resolution is required"
    )]
}

/// The decision the resolver applies for one unmatched sighting.
pub enum ContinuationDecision {
    NewSighting,
    /// The hard law forced a fork (B5 path: no model decision).
    Forked {
        parent: String,
        verdict: Verdict<ContinuationConclusion>,
    },
    /// WQ-13 C5: the auto judge proposed `continued`; the queued decision task
    /// must be applied through the recorded resolution.
    Continued {
        candidate: String,
        task_id: String,
        verdict: Verdict<ContinuationConclusion>,
        previous_remote: String,
        judge: Option<ContinuationJudgeRecord>,
    },
    /// WQ-13 C5: the auto judge proposed `forked`; the queued decision task
    /// mints the fork.
    JudgedFork {
        parent: String,
        task_id: String,
        verdict: Verdict<ContinuationConclusion>,
        judge: Option<ContinuationJudgeRecord>,
    },
    Pending {
        task_id: String,
        candidate: String,
    },
    RefusedContinued,
}

/// The public sighting shape the store resolver passes to the domain.
#[derive(Debug, Clone)]
pub struct ContinuationSighting {
    pub label: String,
    pub folder: String,
    pub remote: String,
    pub declaration: Option<String>,
}

/// Builds the brief and runs the B5 deterministic decision for one unmatched
/// sighting. A task outcome is enqueued here (the recorder only buffers it);
/// an ambiguous sighting returns `Pending` and **mints/fuses nothing**.
///
/// C5 keeps this entry point byte-identical to B5: it delegates to
/// [`decide_continuation_with`] with the `task` policy and no judge.
pub async fn decide_continuation(
    db: &dyn Executor,
    tasks: Option<&TaskRunner>,
    sighting: &ContinuationSighting,
    probe: &dyn OldRemoteProbe,
) -> Result<ContinuationDecision, String> {
    let facts = collect_continuation_facts(db, sighting, probe).await?;
    decide_continuation_with(tasks, facts, ContinuationResolve::Task, None, None).await
}

/// Runs the continuation decision for an already collected brief.
///
/// `task`/`declaration` use the deterministic policy and never consult the
/// judge. `auto` prepares the judge only for a tense brief that no hard law
/// already decides (the engine evaluates the laws before the tension gate and
/// before the provider), then uses the reasoning policy: a missing/failed
/// provider falls back to the task path. A quiet brief and a forced fork never
/// reach the provider.
pub async fn decide_continuation_with(
    tasks: Option<&TaskRunner>,
    facts: ContinuationFacts,
    policy: ContinuationResolve,
    judge: Option<&ContinuationJudge>,
    ai: Option<Arc<dyn AIProvider>>,
) -> Result<ContinuationDecision, String> {
    let auto = policy == ContinuationResolve::Auto;
    let domain = ContinuationDomain::new(facts.clone());
    let brief = domain.collect();
    let consult_provider = auto && brief.tension.is_tense() && !domain.hard_law_fires(&brief);
    let prepared = if consult_provider {
        let judge = match judge {
            Some(judge) => judge.clone(),
            None => match ai {
                Some(provider) => ContinuationJudge::Ai(provider),
                None => ContinuationJudge::unavailable("no AI provider is configured"),
            },
        };
        judge.prepare(&facts).await
    } else if auto {
        ContinuationJudge::unavailable(
            "the brief is quiet or a hard law decides it; the provider is not consulted",
        )
    } else {
        ContinuationJudge::unavailable("auto is off")
    };
    let mut recorder = ContinuationRecorder::new(facts.clone(), "repo_identity");
    let engine_policy = if consult_provider {
        DecisionPolicy::reason()
    } else {
        DecisionPolicy::deterministic()
    };
    let outcome = decide_with_provider(&domain, engine_policy, &prepared, &mut recorder)
        .map_err(|error| format!("identity continuation decision: {error}"))?;
    match outcome {
        DecisionOutcome::Verdict(verdict) => {
            let verdict = normalize_verdict_candidate(verdict, &facts);
            let forced = verdict
                .invariants_applied
                .iter()
                .any(|invariant| invariant.forced);
            match &verdict.conclusion {
                ContinuationConclusion::NewSighting => Ok(ContinuationDecision::NewSighting),
                // The hard law is not a model decision: it keeps the B5
                // forced-fork path (deterministic id, no decision task).
                ContinuationConclusion::Forked { candidate } if forced => {
                    Ok(ContinuationDecision::Forked {
                        parent: candidate.clone(),
                        verdict,
                    })
                }
                ContinuationConclusion::Continued { candidate } if auto => {
                    let previous_remote = facts
                        .primary_candidate()
                        .map(|candidate| candidate.current_remote.clone())
                        .unwrap_or_default();
                    let task_id =
                        enqueue_auto_decision(tasks, &facts, &verdict, prepared.record(), None)
                            .await?;
                    Ok(ContinuationDecision::Continued {
                        candidate: candidate.clone(),
                        task_id,
                        verdict,
                        previous_remote,
                        judge: prepared.record().cloned(),
                    })
                }
                ContinuationConclusion::Forked { candidate } if auto => {
                    let task_id =
                        enqueue_auto_decision(tasks, &facts, &verdict, prepared.record(), None)
                            .await?;
                    Ok(ContinuationDecision::JudgedFork {
                        parent: candidate.clone(),
                        task_id,
                        verdict,
                        judge: prepared.record().cloned(),
                    })
                }
                ContinuationConclusion::Ambiguous { candidate } if auto => {
                    let candidate = candidate.clone();
                    let resolution =
                        ambiguous_resolution(&candidate, &facts, &verdict, prepared.record());
                    let task_id = enqueue_auto_decision(
                        tasks,
                        &facts,
                        &verdict,
                        prepared.record(),
                        Some(resolution),
                    )
                    .await?;
                    Ok(ContinuationDecision::Pending { task_id, candidate })
                }
                ContinuationConclusion::Continued { .. } => {
                    tracing::error!(
                        target: "repo_identity",
                        "the continuation judgement proposed `continued` outside auto; B5 \
                         refuses to apply it without a recorded resolution"
                    );
                    Ok(ContinuationDecision::RefusedContinued)
                }
                ContinuationConclusion::Forked { .. }
                | ContinuationConclusion::Ambiguous { .. } => Err(
                    "the engine returned a tense verdict outside auto; refusing to mint"
                        .to_string(),
                ),
            }
        }
        DecisionOutcome::Task(task) => {
            if let Some(error) = recorder.errors().first() {
                return Err(error.clone());
            }
            let pending = recorder.take_pending();
            let Some(new_task) = pending.into_iter().next() else {
                return Err(format!(
                    "the engine abstained on `{}` but the recorder buffered no task",
                    task.subject
                ));
            };
            let Some(tasks) = tasks else {
                return Err(
                    "the identity sighting is ambiguous but no task store is available; the \
                     sighting stays unresolved"
                        .to_string(),
                );
            };
            let row = match tasks.enqueue(new_task).await {
                Ok(CreateOutcome::Created(row)) | Ok(CreateOutcome::Existing(row)) => row,
                Err(error) => {
                    return Err(format!(
                        "could not enqueue the identity continuation task: {error}"
                    ))
                }
            };
            let task_id = record_id_to_plain(&row.id);
            let candidate = facts
                .primary_candidate()
                .map(|candidate| candidate.repo_id.clone())
                .unwrap_or_default();
            tracing::debug!(
                target: "repo_identity",
                event = "identity_continuation_pending",
                subject = %task.subject,
                candidate = %candidate,
                task = %task_id,
                "identity_continuation_pending"
            );
            Ok(ContinuationDecision::Pending { task_id, candidate })
        }
    }
}

/// Keeps a provider-proposed conclusion attached to a known candidate: a
/// judgement that names an unknown repo falls back to the brief's primary
/// candidate instead of inventing a repo.
fn normalize_verdict_candidate(
    mut verdict: Verdict<ContinuationConclusion>,
    facts: &ContinuationFacts,
) -> Verdict<ContinuationConclusion> {
    let known = |candidate: &str| {
        facts
            .candidates
            .iter()
            .any(|candidate_row| candidate_row.repo_id == candidate)
    };
    let fallback = facts
        .primary_candidate()
        .map(|candidate| candidate.repo_id.clone())
        .unwrap_or_default();
    if fallback.is_empty() {
        return verdict;
    }
    let needs_fallback = match &verdict.conclusion {
        ContinuationConclusion::NewSighting => false,
        ContinuationConclusion::Ambiguous { candidate }
        | ContinuationConclusion::Forked { candidate }
        | ContinuationConclusion::Continued { candidate } => !known(candidate),
    };
    if !needs_fallback {
        return verdict;
    }
    verdict.conclusion = match verdict.conclusion {
        ContinuationConclusion::Ambiguous { .. } => ContinuationConclusion::Ambiguous {
            candidate: fallback,
        },
        ContinuationConclusion::Forked { .. } => ContinuationConclusion::Forked {
            candidate: fallback,
        },
        ContinuationConclusion::Continued { .. } => ContinuationConclusion::Continued {
            candidate: fallback,
        },
        ContinuationConclusion::NewSighting => ContinuationConclusion::NewSighting,
    };
    verdict
}

/// Records the auto decision in the same `memory_reflect` envelope B5 uses,
/// with the brief evidence and the judge/resolution record. The deterministic
/// `active_key` (`memory_reflect:identity:<subject>`) dedups a retry while the
/// task is queued; the returned task id is the decision id used by undo.
async fn enqueue_auto_decision(
    tasks: Option<&TaskRunner>,
    facts: &ContinuationFacts,
    verdict: &Verdict<ContinuationConclusion>,
    judge: Option<&ContinuationJudgeRecord>,
    resolution: Option<JsonValue>,
) -> Result<String, String> {
    let tasks = tasks.ok_or_else(|| {
        "the auto continuation needs a task store to record its decision; the sighting stays \
         unresolved"
            .to_string()
    })?;
    let brief = ContinuationDomain::new(facts.clone()).collect();
    let mut evidence: JsonValue = serde_json::from_str(&decision_evidence_json(
        &brief,
        &verdict.invariants_applied,
        &verdict.rationale,
        "auto",
        facts,
    ))
    .map_err(|error| format!("auto identity decision evidence: {error}"))?;
    if let Some(judge) = judge {
        evidence["judge"] =
            serde_json::to_value(judge).map_err(|error| format!("judge evidence: {error}"))?;
    }
    if let Some(resolution) = resolution {
        evidence["resolution"] = resolution;
    }
    let project = facts
        .primary_candidate()
        .map(|candidate| candidate.repo_id.clone())
        .unwrap_or_else(|| facts.label.clone());
    let new_task = NewTask::identity_reflection(
        &project,
        &brief.subject,
        &verdict.rationale,
        "auto",
        &evidence.to_string(),
        "repo_identity_auto",
    )
    .map_err(|error| format!("invalid auto identity task envelope: {error}"))?;
    let row = match tasks.enqueue(new_task).await {
        Ok(CreateOutcome::Created(row)) | Ok(CreateOutcome::Existing(row)) => row,
        Err(error) => {
            return Err(format!(
                "could not enqueue the auto identity decision: {error}"
            ))
        }
    };
    Ok(record_id_to_plain(&row.id))
}

/// The resolution record of an auto `ambiguous` verdict. The task stays
/// queued; the record carries the provider rationale, confidence and evidence.
fn ambiguous_resolution(
    candidate: &str,
    facts: &ContinuationFacts,
    verdict: &Verdict<ContinuationConclusion>,
    judge: Option<&ContinuationJudgeRecord>,
) -> JsonValue {
    let mut resolution = json!({
        "outcome": "ambiguous",
        "reason": verdict.rationale,
        "confidence": confidence_name(verdict.confidence),
        "actor": "repo_identity_auto",
        "at": observed_at(),
        "task_status": "queued",
        "candidate": candidate,
        "remote": facts.remote,
    });
    if let Some(judge) = judge {
        if let Ok(value) = serde_json::to_value(judge) {
            resolution["judge"] = value;
        }
    }
    resolution
}

/// Collects the candidate evidence for one unmatched sighting.
///
/// The candidate query is bounded (the `repo` table is one row per repo). The
/// `commit`/`source_file` lookups are best-effort observations: a failure is
/// logged and the signal is reported as absent, never as a verdict. The old
/// remote is probed only for a plausible candidate.
pub async fn collect_continuation_facts(
    db: &dyn Executor,
    sighting: &ContinuationSighting,
    probe: &dyn OldRemoteProbe,
) -> Result<ContinuationFacts, String> {
    let local = collect_git_evidence(&sighting.folder, 5_000, 1_048_576).await;
    if let Some(error) = &local.error {
        tracing::debug!(
            target: "repo_identity",
            folder = %sighting.folder,
            "continuation: local git evidence unavailable: {error}"
        );
    }
    let local_hashes = local.hashes();
    let candidates = load_candidate_repos(db).await?;
    let mut collected = Vec::new();
    for candidate in candidates {
        let label_match = !sighting.label.trim().is_empty()
            && candidate.label.eq_ignore_ascii_case(sighting.label.trim());
        let path_match = !sighting.remote.is_empty()
            && !candidate.remote.is_empty()
            && remote_path(&sighting.remote) == remote_path(&candidate.remote);
        let history = load_remote_history(db, &candidate.repo_id).await?;
        let old_remote = history
            .iter()
            .find(|row| row.active)
            .map(|row| row.remote.clone())
            .filter(|remote| !remote.is_empty())
            .unwrap_or_else(|| candidate.remote.clone());
        let stored_commits = load_commit_hashes(db, &candidate.repo_id).await;
        let stored_files = load_source_files(db, &candidate.repo_id).await;
        let ancestry = AncestryOverlap::compute(&local.oids, &stored_commits);
        let tree = TreeOverlap::compute(&local_hashes, &stored_files.hashes);
        let layout = LayoutComparison::compute(&local, &stored_files.paths);
        let declaration_match = sighting.declaration.as_deref() == Some(candidate.repo_id.as_str());
        let plausible = (label_match || path_match)
            && (path_match
                || ancestry.shared > 0
                || tree.shared > 0
                || layout.matches
                || declaration_match);
        if !plausible {
            continue;
        }
        let reachability = if old_remote.is_empty() {
            OldRemoteReachability::Unknown
        } else {
            probe.probe(&old_remote).await
        };
        collected.push(ContinuationCandidate {
            repo_id: candidate.repo_id,
            label: candidate.label,
            current_remote: candidate.remote,
            remote_history: history.into_iter().map(|row| row.remote).collect(),
            old_remote,
            old_remote_reachability: reachability,
            ancestry,
            tree,
            layout,
            remote_path_match: path_match,
            declaration_match,
        });
    }
    collected.sort_by(|a, b| {
        b.remote_path_match
            .cmp(&a.remote_path_match)
            .then_with(|| b.positive_signals().len().cmp(&a.positive_signals().len()))
            .then_with(|| b.label.cmp(&a.label))
            .then_with(|| a.repo_id.cmp(&b.repo_id))
    });
    Ok(ContinuationFacts {
        subject: if sighting.remote.is_empty() {
            sighting.label.clone()
        } else {
            sighting.remote.clone()
        },
        label: sighting.label.clone(),
        folder: sighting.folder.clone(),
        remote: sighting.remote.clone(),
        declaration: sighting.declaration.clone(),
        candidates: collected,
    })
}

fn remote_path(remote: &str) -> &str {
    remote
        .split_once('/')
        .map(|(_, path)| path)
        .unwrap_or(remote)
}

/// Normalizes a decoded record id to the canonical wrapped form
/// (`repo:⟨ulid⟩`), so a candidate id compares equal to the resolver's ids.
fn canonical_repo_id(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    format_record_id("repo", raw)
}

pub(crate) fn repo_ulid(repo_id: &str) -> Option<String> {
    let key = repo_id.trim().strip_prefix("repo:")?;
    let key = key
        .strip_prefix('⟨')
        .and_then(|key| key.strip_suffix('⟩'))
        .unwrap_or(key);
    (key.len() == 26 && ulid::Ulid::from_string(key).is_ok()).then(|| key.to_string())
}

struct CandidateRepo {
    repo_id: String,
    label: String,
    remote: String,
}

struct RemoteHistoryRow {
    remote: String,
    active: bool,
}

struct StoredFiles {
    paths: Vec<String>,
    hashes: Vec<String>,
}

async fn load_candidate_repos(db: &dyn Executor) -> Result<Vec<CandidateRepo>, String> {
    let outcome = db
        .smart_query(
            "SELECT id, label, name, remote FROM repo WHERE status = 'active' LIMIT 500;",
            Vars::new(),
        )
        .await
        .map_err(|error| format!("repo candidate lookup: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&rows)
        .into_iter()
        .filter_map(|row| {
            let repo_id = canonical_repo_id(&rows::record_id(rows::field(row, "id")));
            if !is_safe_record_id(&repo_id) {
                return None;
            }
            let label = {
                let label = rows::scalar_string(rows::field(row, "label"));
                if label.trim().is_empty() {
                    rows::scalar_string(rows::field(row, "name"))
                } else {
                    label
                }
            };
            Some(CandidateRepo {
                repo_id,
                label,
                remote: rows::scalar_string(rows::field(row, "remote")),
            })
        })
        .collect())
}

async fn load_remote_history(
    db: &dyn Executor,
    repo_id: &str,
) -> Result<Vec<RemoteHistoryRow>, String> {
    let Some(ulid) = repo_ulid(repo_id) else {
        return Ok(Vec::new());
    };
    let mut vars = Vars::new();
    vars.insert("repo".into(), Value::RecordId(RecordId::new("repo", ulid)));
    let outcome = db
        .smart_query(
            "SELECT remote, active FROM repo_remote WHERE repo = $repo ORDER BY first_seen;",
            vars,
        )
        .await
        .map_err(|error| format!("repo_remote candidate lookup: {error}"))?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&rows)
        .into_iter()
        .map(|row| RemoteHistoryRow {
            remote: rows::scalar_string(rows::field(row, "remote")),
            active: matches!(rows::field(row, "active"), Value::Bool(true)),
        })
        .collect())
}

async fn load_commit_hashes(db: &dyn Executor, repo_id: &str) -> Vec<String> {
    let Some(ulid) = repo_ulid(repo_id) else {
        return Vec::new();
    };
    let mut vars = Vars::new();
    vars.insert("repo".into(), Value::RecordId(RecordId::new("repo", ulid)));
    match db
        .smart_query(
            "SELECT hash FROM commit WHERE repo = $repo LIMIT 5000;",
            vars,
        )
        .await
    {
        Ok(outcome) => {
            let rows = rows::normalize_rows(&outcome).unwrap_or_default();
            rows::object_rows(&rows)
                .into_iter()
                .map(|row| rows::scalar_string(rows::field(row, "hash")))
                .filter(|hash| !hash.trim().is_empty())
                .collect()
        }
        Err(error) => {
            tracing::debug!(
                target: "repo_identity",
                repo = %repo_id,
                "continuation: commit ancestry unavailable: {error}"
            );
            Vec::new()
        }
    }
}

async fn load_source_files(db: &dyn Executor, repo_id: &str) -> StoredFiles {
    let Some(ulid) = repo_ulid(repo_id) else {
        return StoredFiles {
            paths: Vec::new(),
            hashes: Vec::new(),
        };
    };
    let mut vars = Vars::new();
    vars.insert("repo".into(), Value::RecordId(RecordId::new("repo", ulid)));
    match db
        .smart_query(
            "SELECT path, hash FROM source_file WHERE id[0] = $repo LIMIT 5000;",
            vars,
        )
        .await
    {
        Ok(outcome) => {
            let rows = rows::normalize_rows(&outcome).unwrap_or_default();
            let objects = rows::object_rows(&rows);
            let paths = objects
                .iter()
                .map(|row| rows::scalar_string(rows::field(row, "path")))
                .filter(|path| !path.trim().is_empty())
                .collect();
            let mut hashes: Vec<String> = objects
                .iter()
                .map(|row| rows::scalar_string(rows::field(row, "hash")))
                .filter(|hash| !hash.trim().is_empty())
                .collect();
            hashes.sort();
            hashes.dedup();
            StoredFiles { paths, hashes }
        }
        Err(error) => {
            tracing::debug!(
                target: "repo_identity",
                repo = %repo_id,
                "continuation: stored source files unavailable: {error}"
            );
            StoredFiles {
                paths: Vec::new(),
                hashes: Vec::new(),
            }
        }
    }
}

/// The deterministic fork id: a ULID derived from the recorded decision key
/// (the task id for a resolution, `subject+parent` for a forced verdict). It
/// is still an assigned `repo:<ulid>`; deriving it from the decision key makes
/// a retry idempotent (no second repo can be minted for the same decision).
pub fn deterministic_repo_id(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    format_record_id("repo", &ulid::Ulid::from_bytes(bytes).to_string())
}
#[cfg(test)]
mod tests {
    use super::*;
    use ibis_decide::{decide, MemoryRecorder};

    use crate::identity::ContinuationOutcome;

    const PARENT: &str = "repo:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩";
    fn continuation_candidate(
        reachability: OldRemoteReachability,
        signals: bool,
    ) -> ContinuationCandidate {
        ContinuationCandidate {
            repo_id: PARENT.to_string(),
            label: "Ibis".to_string(),
            current_remote: "gitlab.com/acme/ibis".to_string(),
            remote_history: vec!["gitlab.com/acme/ibis".to_string()],
            old_remote: "gitlab.com/acme/ibis".to_string(),
            old_remote_reachability: reachability,
            ancestry: AncestryOverlap {
                shared: if signals { 2 } else { 0 },
                local_total: 2,
                candidate_total: 2,
            },
            tree: TreeOverlap {
                shared: if signals { 2 } else { 0 },
                local_total: 2,
                candidate_total: 2,
                local_fingerprint: "local".into(),
                candidate_fingerprint: "candidate".into(),
            },
            layout: LayoutComparison {
                matches: signals,
                local_dirs: vec!["src".into()],
                stored_dirs: vec!["src".into()],
                local_extensions: vec!["rs".into()],
                stored_extensions: vec!["rs".into()],
            },
            remote_path_match: signals,
            declaration_match: false,
        }
    }

    fn continuation_facts(candidate: ContinuationCandidate) -> ContinuationFacts {
        ContinuationFacts {
            subject: "github.com/acme/ibis".to_string(),
            label: "Ibis".to_string(),
            folder: "C:/work/ibis".to_string(),
            remote: "github.com/acme/ibis".to_string(),
            declaration: None,
            candidates: vec![candidate],
        }
    }

    struct HostileContinuationDomain(ContinuationDomain);

    impl DecisionDomain for HostileContinuationDomain {
        type Conclusion = ContinuationConclusion;

        fn collect(&self) -> Brief {
            self.0.collect()
        }

        fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
            self.0.invariants()
        }

        fn judge(&self, _brief: &Brief) -> Judgement<Self::Conclusion> {
            Judgement {
                conclusion: ContinuationConclusion::Continued {
                    candidate: PARENT.to_string(),
                },
                confidence: Confidence::Certain,
                rationale: "the hostile judgement says continue".to_string(),
                reversible_by: ReversibleBy::None,
            }
        }
    }

    #[test]
    fn continuation_rename_brief_abstains_and_buffers_the_identity_task() {
        let facts = continuation_facts(continuation_candidate(OldRemoteReachability::Dead, true));
        let domain = ContinuationDomain::new(facts.clone());
        let mut recorder = ContinuationRecorder::new(facts, "test");
        let outcome =
            decide(&domain, DecisionPolicy::deterministic(), &mut recorder).expect("decision");

        let task = match &outcome {
            DecisionOutcome::Task(task) => task,
            other => panic!("expected a task, got {other:?}"),
        };
        assert_eq!(task.subject, "github.com/acme/ibis");
        assert_eq!(task.policy, ibis_decide::OnAbstain::Task);
        assert!(
            task.reason.contains("recorded resolution"),
            "the task explains the abstention: {}",
            task.reason
        );
        assert!(
            task.invariants_applied.iter().any(|invariant| invariant.id
                == "no_single_source_concludes_continuation"
                && invariant.detail.contains("ancestry")),
            "the single-source advisory is recorded: {:?}",
            task.invariants_applied
        );
        assert_eq!(recorder.errors().len(), 0);
        assert_eq!(recorder.pending().len(), 1);
        let envelope = &recorder.pending()[0];
        assert_eq!(
            envelope.kind,
            ibis_optimization::tasks::TASK_KIND_MEMORY_REFLECT
        );
        assert_eq!(envelope.project, PARENT);
        assert_eq!(
            envelope.active_key,
            "memory_reflect:identity:github.com/acme/ibis"
        );
        assert!(envelope.params.cluster_id.is_none());
        assert_eq!(
            envelope.params.decision_subject.as_deref(),
            Some("github.com/acme/ibis")
        );
        assert_eq!(envelope.params.decision_policy.as_deref(), Some("task"));
        let evidence: serde_json::Value =
            serde_json::from_str(envelope.params.decision_evidence.as_deref().unwrap())
                .expect("evidence json");
        assert_eq!(evidence["candidate"], PARENT);
        assert_eq!(evidence["remote"], "github.com/acme/ibis");
        assert_eq!(evidence["tension"], "tense");
        assert!(!evidence["evidence"].as_array().unwrap().is_empty());
    }

    #[test]
    fn live_old_remote_forces_fork_against_a_hostile_judgement() {
        let facts = continuation_facts(continuation_candidate(OldRemoteReachability::Live, false));
        let domain = HostileContinuationDomain(ContinuationDomain::new(facts));
        let mut recorder = MemoryRecorder::<ContinuationConclusion>::new();
        let outcome =
            decide(&domain, DecisionPolicy::deterministic(), &mut recorder).expect("decision");
        let verdict = outcome.verdict().expect("a forced verdict, not a task");
        assert_eq!(
            verdict.conclusion,
            ContinuationConclusion::Forked {
                candidate: PARENT.to_string()
            }
        );
        assert_eq!(verdict.confidence, Confidence::Certain);
        assert!(verdict.rationale.contains("forced the conclusion"));
        assert!(verdict.rationale.contains("still live"));
        assert!(verdict
            .invariants_applied
            .iter()
            .any(|invariant| { invariant.id == "live_old_remote_is_a_fork" && invariant.forced }));
        assert!(recorder.tasks().is_empty());
    }

    #[test]
    fn no_evidence_is_a_new_sighting_not_a_task() {
        let facts = continuation_facts(continuation_candidate(
            OldRemoteReachability::Unknown,
            false,
        ));
        let domain = ContinuationDomain::new(facts.clone());
        let mut recorder = ContinuationRecorder::new(facts, "test");
        let outcome =
            decide(&domain, DecisionPolicy::deterministic(), &mut recorder).expect("decision");
        let verdict = outcome.verdict().expect("a verdict, not a task");
        assert_eq!(verdict.conclusion, ContinuationConclusion::NewSighting);
        assert_eq!(recorder.pending().len(), 0);
        assert_eq!(recorder.errors().len(), 0);
    }

    #[test]
    fn a_single_machine_source_still_abstains() {
        let mut candidate = continuation_candidate(OldRemoteReachability::Dead, false);
        candidate.ancestry.shared = 1;
        let facts = continuation_facts(candidate);
        let domain = ContinuationDomain::new(facts.clone());
        let mut recorder = ContinuationRecorder::new(facts, "test");
        let outcome =
            decide(&domain, DecisionPolicy::deterministic(), &mut recorder).expect("decision");
        let task = match &outcome {
            DecisionOutcome::Task(task) => task,
            other => panic!("expected a task, got {other:?}"),
        };
        let advisory = task
            .invariants_applied
            .iter()
            .find(|invariant| invariant.id == "no_single_source_concludes_continuation")
            .expect("the single-source advisory");
        assert!(advisory.detail.contains("ancestry"), "{}", advisory.detail);
        assert_eq!(recorder.pending().len(), 1);
    }

    #[test]
    fn continuation_outcomes_parse_and_classify_probe_errors() {
        assert_eq!(
            ContinuationOutcome::parse("continued"),
            Some(ContinuationOutcome::Continued)
        );
        assert_eq!(
            ContinuationOutcome::parse(" Forked "),
            Some(ContinuationOutcome::Forked)
        );
        assert_eq!(
            ContinuationOutcome::parse("ambiguous"),
            Some(ContinuationOutcome::Ambiguous)
        );
        assert_eq!(ContinuationOutcome::parse("fused"), None);

        assert_eq!(
            classify_probe_error("fatal: could not resolve host: gitlab.com"),
            OldRemoteReachability::Dead
        );
        assert_eq!(
            classify_probe_error("fatal: repository 'https://x/y' not found"),
            OldRemoteReachability::Dead
        );
        assert_eq!(
            classify_probe_error("fatal: Authentication failed for 'https://x/y'"),
            OldRemoteReachability::Unknown
        );
        assert_eq!(
            classify_probe_error("ssh: connect to host x port 22: Connection refused"),
            OldRemoteReachability::Dead
        );
        assert_eq!(
            classify_probe_error("something else"),
            OldRemoteReachability::Unknown
        );
    }

    /// A fake AI provider that returns a canned judge reply. No model call.
    struct FakeJudgeAi(String);

    #[async_trait]
    impl AIProvider for FakeJudgeAi {
        fn name(&self) -> &str {
            "fake-judge-ai"
        }

        fn model(&self) -> Option<&str> {
            Some("fake-judge-model")
        }

        async fn is_functional(&self) -> bool {
            true
        }

        async fn generate_content(
            &self,
            _contents: &[Content],
            _config: GenerationConfig,
        ) -> Result<ibis_ai::Candidate, ibis_ai::AiError> {
            Ok(ibis_ai::Candidate {
                content: Content::text(self.0.clone()),
                ..Default::default()
            })
        }
    }

    #[tokio::test]
    async fn continuation_judge_parses_a_cited_verdict_and_rejects_an_empty_rationale() {
        let facts = continuation_facts(continuation_candidate(OldRemoteReachability::Dead, true));
        let judge = ContinuationJudge::Ai(Arc::new(FakeJudgeAi(
            r#"{"conclusion":"continued","confidence":"probable","rationale":"the ancestry and tree continue the repo; the old remote is dead","reversible_by":"ibis identity undo --decision <id> --reason <text>"}"#
                .to_string(),
        )))
        .prepare(&facts)
        .await;
        let record = judge.record().expect("the provider record");
        assert_eq!(record.provider, "fake-judge-ai");
        assert_eq!(record.model.as_deref(), Some("fake-judge-model"));
        let judgement = judge
            .judge(&ContinuationDomain::new(facts.clone()).collect())
            .expect("the parsed judgement");
        assert_eq!(
            judgement.conclusion,
            ContinuationConclusion::Continued {
                candidate: PARENT.to_string()
            }
        );
        assert_eq!(judgement.confidence, Confidence::Probable);
        assert!(judgement.rationale.contains("ancestry"));
        assert!(matches!(
            judgement.reversible_by,
            ReversibleBy::Action(ref action) if action.contains("identity undo")
        ));

        // A reply with no rationale is Unavailable: the policy tasks.
        let judge = ContinuationJudge::Ai(Arc::new(FakeJudgeAi(
            r#"{"conclusion":"continued","rationale":"   "}"#.to_string(),
        )))
        .prepare(&facts)
        .await;
        assert!(
            matches!(judge, ContinuationJudge::Unavailable { .. }),
            "{judge:?}"
        );
        assert!(judge
            .judge(&ContinuationDomain::new(facts).collect())
            .is_err());
    }
}
