//! A small, synchronous decision engine built on three constraints.
//!
//! - **C1 — evidence as facts.** [`Evidence`] carries `kind`, `source`,
//!   `observed_at` and a payload; a score also carries its method.
//! - **C2 — invariants are laws.** The runner evaluates [`Invariant`]s before
//!   the tension gate. A hard invariant forces its conclusion even when the
//!   brief is tense and no provider is wired; advisory invariants are recorded
//!   and never force.
//! - **C3 — every verdict is explained and reversible.** A [`Verdict`] carries
//!   a non-empty rationale, its sources, the invariants applied, a
//!   [`ReversibleBy`] action and any acceptance flags. The runner — not the
//!   domain — calls the [`Recorder`], so recording cannot be skipped. An
//!   abstention is recorded as a [`Task`] too: "we did not decide" has an
//!   audit trail.
//!
//! [`DecisionPolicy`] chooses the mode and the abstention policy. No I/O, no
//! runtime, no dependencies, no domain types. A provider is injected through
//! [`JudgeProvider`]; the default [`NoProvider`] turns a tense brief into a
//! task (or an accept-with-flag verdict) according to the policy.

#![forbid(unsafe_code)]

use std::fmt;

/// Milliseconds since the Unix epoch, supplied by the collector.
pub type ObservedAt = u64;

/// The value a collector observed.
#[derive(Debug, Clone, PartialEq)]
pub enum EvidenceValue {
    /// A raw fact, exactly as observed.
    Fact(String),
    /// A score together with the method that produced it. The enclosing
    /// [`Evidence`] carries `source` and `observed_at`, so it never loses its
    /// provenance.
    Score {
        /// The numeric value produced by `method`.
        value: f64,
        /// How the value was computed (for example `merge-base --is-ancestor`).
        method: String,
    },
}

/// One observation about the subject.
#[derive(Debug, Clone, PartialEq)]
pub struct Evidence {
    /// What was observed (for example `configured_url` or `origin_remote`).
    pub kind: String,
    /// Who observed it (for example `config`, `git` or `preflight`).
    pub source: String,
    /// When it was observed, in milliseconds since the Unix epoch.
    pub observed_at: ObservedAt,
    /// The observation itself.
    pub payload: EvidenceValue,
}

impl Evidence {
    /// Records a raw fact.
    pub fn fact(
        kind: impl Into<String>,
        source: impl Into<String>,
        observed_at: ObservedAt,
        value: impl Into<String>,
    ) -> Self {
        Self {
            kind: kind.into(),
            source: source.into(),
            observed_at,
            payload: EvidenceValue::Fact(value.into()),
        }
    }

    /// Records a score with the method that produced it.
    pub fn score(
        kind: impl Into<String>,
        source: impl Into<String>,
        observed_at: ObservedAt,
        value: f64,
        method: impl Into<String>,
    ) -> Self {
        Self {
            kind: kind.into(),
            source: source.into(),
            observed_at,
            payload: EvidenceValue::Score {
                value,
                method: method.into(),
            },
        }
    }
}

/// Whether the evidence is unambiguous in one direction, or contradictory.
///
/// The tension test is a collector output, never a hidden threshold. A tense
/// brief carries the observed contradiction so a task can explain it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tension {
    /// The evidence points one way; rules may decide.
    Quiet,
    /// Signals contradict; the case needs judgement or an abstention.
    Tense {
        /// Why the collector considers the evidence tense (for example
        /// `old remote still live but the declaration says continue`).
        reason: String,
    },
}

impl Tension {
    /// True when the brief needs judgement or an abstention.
    pub fn is_tense(&self) -> bool {
        matches!(self, Self::Tense { .. })
    }

    /// The contradiction that made the brief tense, if any.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Quiet => None,
            Self::Tense { reason } => Some(reason.as_str()),
        }
    }
}

/// The evidence gathered for one subject, ready for judgement.
#[derive(Debug, Clone, PartialEq)]
pub struct Brief {
    /// The subject the evidence is about (a project name, a memory id, ...).
    pub subject: String,
    /// The facts and scores, in collection order.
    pub evidence: Vec<Evidence>,
    /// Whether the evidence is quiet or tense.
    pub tension: Tension,
}

impl Brief {
    /// Builds a brief from already collected evidence.
    pub fn new(subject: impl Into<String>, evidence: Vec<Evidence>, tension: Tension) -> Self {
        Self {
            subject: subject.into(),
            evidence,
            tension,
        }
    }

    /// The first fact with `kind`, if any. Scores are not facts.
    pub fn fact(&self, kind: &str) -> Option<&str> {
        self.evidence.iter().find_map(|evidence| {
            if evidence.kind != kind {
                return None;
            }
            match &evidence.payload {
                EvidenceValue::Fact(value) => Some(value.as_str()),
                EvidenceValue::Score { .. } => None,
            }
        })
    }

    /// The contradiction that made the brief tense, if any.
    pub fn tension_reason(&self) -> Option<&str> {
        self.tension.reason()
    }

    /// Distinct provenance sources, in first-seen order.
    pub fn sources(&self) -> Vec<String> {
        let mut sources: Vec<String> = Vec::new();
        for evidence in &self.evidence {
            if !sources.contains(&evidence.source) {
                sources.push(evidence.source.clone());
            }
        }
        sources
    }
}

/// The confidence the judgement states for its conclusion.
///
/// Not a collector score: it never replaces evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// The conclusion follows by construction.
    Certain,
    /// The conclusion is well supported but arguable.
    Probable,
    /// The conclusion is the best available reading of ambiguous evidence.
    Uncertain,
}

/// How a verdict can be undone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReversibleBy {
    /// The verdict changes nothing that needs undoing.
    None,
    /// The action that reverses the verdict.
    Action(String),
}

impl ReversibleBy {
    /// Builds an action from a description.
    pub fn action(description: impl Into<String>) -> Self {
        Self::Action(description.into())
    }
}

/// How strongly an invariant binds the verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// A law: when it fires, its conclusion replaces the judgement's.
    Hard,
    /// A signal: recorded as a warning, never forces a conclusion.
    Advisory,
}

/// An invariant that fired while the runner enforced the laws.
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedInvariant {
    /// The declared invariant id.
    pub id: &'static str,
    /// Hard or advisory.
    pub severity: Severity,
    /// The invariant's own rationale, so a later reader can change the law
    /// without arguing in a case.
    pub rationale: &'static str,
    /// What the invariant observed in this brief.
    pub detail: String,
    /// True for the hard invariant that forced the conclusion. A second hard
    /// invariant that also fires is recorded but does not force.
    pub forced: bool,
}

/// A hard invariant's case-specific hit.
#[derive(Debug, Clone, PartialEq)]
pub struct HardHit<C> {
    /// What the invariant observed in this brief.
    pub detail: String,
    /// The conclusion the law forces.
    pub conclusion: C,
    /// The action that undoes the forced conclusion.
    pub reversible_by: ReversibleBy,
}

/// The two ways an invariant can bind.
pub enum InvariantKind<C> {
    /// A law. Firing always supplies a conclusion and an undo action.
    Hard(fn(&Brief) -> Option<HardHit<C>>),
    /// A warning. Each returned detail is recorded; none can force.
    Advisory(fn(&Brief) -> Vec<String>),
}

/// A declared invariant: a law or an advisory, with its own rationale.
pub struct Invariant<C> {
    /// Stable id used in [`AppliedInvariant`] and telemetry.
    pub id: &'static str,
    /// Why this invariant exists, independent of any one case.
    pub rationale: &'static str,
    /// The evaluation and its severity.
    pub kind: InvariantKind<C>,
}

impl<C> Invariant<C> {
    /// Declares a law. Firing forces `check`'s conclusion.
    pub fn hard(
        id: &'static str,
        rationale: &'static str,
        check: fn(&Brief) -> Option<HardHit<C>>,
    ) -> Self {
        Self {
            id,
            rationale,
            kind: InvariantKind::Hard(check),
        }
    }

    /// Declares an advisory. Each fired detail is recorded and never forces.
    pub fn advisory(
        id: &'static str,
        rationale: &'static str,
        check: fn(&Brief) -> Vec<String>,
    ) -> Self {
        Self {
            id,
            rationale,
            kind: InvariantKind::Advisory(check),
        }
    }
}

/// What a domain's judgement proposes before the laws are applied.
#[derive(Debug, Clone, PartialEq)]
pub struct Judgement<C> {
    /// The proposed conclusion.
    pub conclusion: C,
    /// The judgement's stated confidence.
    pub confidence: Confidence,
    /// Why this conclusion, which facts it used and which it discounted.
    pub rationale: String,
    /// How the proposed conclusion could be undone.
    pub reversible_by: ReversibleBy,
}

/// The recorded result of one decision.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict<C> {
    /// The subject the verdict is about.
    pub subject: String,
    /// The final conclusion (the invariant's, when a hard invariant fired).
    pub conclusion: C,
    /// The final confidence. A forced verdict is [`Confidence::Certain`].
    pub confidence: Confidence,
    /// Distinct provenance sources consulted, in first-seen order.
    pub sources: Vec<String>,
    /// The final rationale. Never empty.
    pub rationale: String,
    /// Every invariant that fired, with the one that forced marked.
    pub invariants_applied: Vec<AppliedInvariant>,
    /// How the final conclusion can be undone.
    pub reversible_by: ReversibleBy,
    /// Acceptance flags (for example `accepted_with_flag: ...`). Empty for a
    /// normal or forced verdict.
    pub flags: Vec<String>,
}

/// What to do when the evidence is tense and no judgement provider decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnAbstain {
    /// Return a [`Task`] for the caller to queue and resolve out of band.
    Task,
    /// Return a [`Task`] for the caller to ask the human/agent.
    Ask,
    /// Accept the deterministic judgement with an explicit flag.
    AcceptWithFlag,
}

impl OnAbstain {
    /// Stable name used in logs and task payloads.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Ask => "ask",
            Self::AcceptWithFlag => "accept_with_flag",
        }
    }
}

/// The per-domain decision policy: mode plus what to do on a tense brief.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecisionPolicy {
    /// The engine mode.
    pub mode: Mode,
    /// The abstention policy for a tense brief without a provider.
    pub on_abstain: OnAbstain,
}

impl DecisionPolicy {
    /// A policy with the given mode and the safe `Task` abstention default.
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            on_abstain: OnAbstain::Task,
        }
    }

    /// Quiet cases are judged; tense cases become tasks.
    pub fn deterministic() -> Self {
        Self::new(Mode::Deterministic)
    }

    /// Quiet cases are judged; tense cases go to the injected provider.
    pub fn reason() -> Self {
        Self::new(Mode::Reason)
    }

    /// As [`Self::reason`], with the provider allowed to propose inside the
    /// abstention band (the band policy is a later wave).
    pub fn reason_arbitrate() -> Self {
        Self::new(Mode::ReasonArbitrate)
    }

    /// Replaces the abstention policy.
    pub fn with_on_abstain(self, on_abstain: OnAbstain) -> Self {
        Self { on_abstain, ..self }
    }
}

/// An abstention that must be resolved out of band.
///
/// It carries the full brief (so the resolver sees the evidence, not a
/// pre-digested verdict), the reason, the policy and any advisory findings.
#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    /// The subject the decision is about.
    pub subject: String,
    /// The evidence that made the case tense.
    pub brief: Brief,
    /// Why the engine abstained (the tension reason plus the policy).
    pub reason: String,
    /// Task or ask.
    pub policy: OnAbstain,
    /// Distinct provenance sources consulted.
    pub sources: Vec<String>,
    /// Advisory invariants that fired before the abstention.
    pub invariants_applied: Vec<AppliedInvariant>,
}

/// The result of one decision: a verdict or an abstention.
#[derive(Debug, Clone, PartialEq)]
pub enum DecisionOutcome<C> {
    /// The engine decided.
    Verdict(Verdict<C>),
    /// The engine abstained and recorded a task.
    Task(Task),
}

impl<C> DecisionOutcome<C> {
    /// The verdict, when the engine decided.
    pub fn verdict(&self) -> Option<&Verdict<C>> {
        match self {
            Self::Verdict(verdict) => Some(verdict),
            Self::Task(_) => None,
        }
    }

    /// The task, when the engine abstained.
    pub fn task(&self) -> Option<&Task> {
        match self {
            Self::Verdict(_) => None,
            Self::Task(task) => Some(task),
        }
    }
}

/// The sink that receives every decision.
///
/// Recording is infallible by contract: a recorder that persists to I/O handles
/// its own failures. The engine guarantees exactly one call per decision — a
/// verdict or a task — by the runner, and cannot be skipped by a domain.
pub trait Recorder<C> {
    /// Records a verdict.
    fn record_verdict(&mut self, verdict: &Verdict<C>);
    /// Records an abstention.
    fn record_task(&mut self, task: &Task);
}

/// An in-memory recorder for tests and callers that inspect the decisions.
#[derive(Debug)]
pub struct MemoryRecorder<C> {
    verdicts: Vec<Verdict<C>>,
    tasks: Vec<Task>,
}

impl<C> MemoryRecorder<C> {
    /// Creates an empty recorder.
    pub fn new() -> Self {
        Self {
            verdicts: Vec::new(),
            tasks: Vec::new(),
        }
    }

    /// The verdicts recorded so far, in order.
    pub fn verdicts(&self) -> &[Verdict<C>] {
        &self.verdicts
    }

    /// The tasks recorded so far, in order.
    pub fn tasks(&self) -> &[Task] {
        &self.tasks
    }
}

impl<C> Default for MemoryRecorder<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C: Clone> Recorder<C> for MemoryRecorder<C> {
    fn record_verdict(&mut self, verdict: &Verdict<C>) {
        self.verdicts.push(verdict.clone());
    }

    fn record_task(&mut self, task: &Task) {
        self.tasks.push(task.clone());
    }
}

// ─────────────────────────────────────────────────────────────────────────
// WQ-13 C3 — learning from resolved decisions
// ─────────────────────────────────────────────────────────────────────────

/// One resolved decision that overturns an earlier conclusion.
///
/// The event is a **new fact**: the original verdict/task/evidence is never
/// rewritten. It carries the original decision id, the two conclusions, the
/// provenance sources, a digest of the evidence and the resolution reason, so
/// a store can append it verbatim and a later reader can audit it without the
/// engine knowing the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearningEvent {
    /// The original decision (`task:<id>`, `memory:<id>`, ...).
    pub decision_id: String,
    /// The decision domain (`identity`, `conflict`, `promotion`, ...).
    pub domain: String,
    /// The subject the decision was about.
    pub subject: String,
    /// The conclusion the engine reached before the resolution.
    pub original_conclusion: String,
    /// The conclusion the resolution applied.
    pub resolved_conclusion: String,
    /// Provenance sources of the original conclusion plus the resolution's own
    /// provenance label (`human:<actor>`, `judge:<provider>`, ...).
    pub sources: Vec<String>,
    /// `sha256:<hex>` of the canonical evidence the original conclusion used.
    pub evidence_digest: String,
    /// Why the resolution overturned the original conclusion. Never empty.
    pub reason: String,
    /// When the resolution was applied, in milliseconds since the Unix epoch.
    pub resolved_at: ObservedAt,
}

/// The priors seam: how much weight a source carries for a conclusion in a
/// domain.
///
/// The engine never knows the store. An in-memory implementation folds events
/// with [`Priors::learn`]; a store adapter appends the event and rehydrates
/// the fold. The prior is a score with provenance, never a threshold.
pub trait Priors {
    /// The current weight of `source` for `conclusion` in `domain`, in
    /// `[0.0, 1.0]`.
    fn prior(&self, domain: &str, source: &str, conclusion: &str) -> f64;

    /// Folds one resolved decision into the priors. Append-only by contract:
    /// the event is never rewritten.
    fn learn(&mut self, event: &LearningEvent);
}

/// A judgement provider for [`Mode::Reason`] and [`Mode::ReasonArbitrate`].
///
/// The engine never knows how the provider works. A provider must return a
/// cited, non-empty rationale; the runner rejects an empty one.
pub trait JudgeProvider<C> {
    /// Judges a tense brief.
    fn judge(&self, brief: &Brief) -> Result<Judgement<C>, ProviderError>;
}

/// Why a provider could not judge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    /// No provider is wired; the policy decides whether to task or flag.
    Unavailable,
    /// The provider ran and failed (timeout, transport, parse, ...).
    Failed(String),
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => write!(f, "no judgement provider is wired"),
            Self::Failed(message) => write!(f, "the judgement provider failed: {message}"),
        }
    }
}

impl std::error::Error for ProviderError {}

/// The default provider: always unavailable, so the policy handles the tense
/// brief without inventing a verdict.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProvider;

impl<C> JudgeProvider<C> for NoProvider {
    fn judge(&self, _brief: &Brief) -> Result<Judgement<C>, ProviderError> {
        Err(ProviderError::Unavailable)
    }
}

/// One decision domain: how to collect facts, which laws bind, and how to judge.
///
/// No `record` method: the runner owns the single [`Recorder`] call.
pub trait DecisionDomain {
    /// The domain's conclusion type. The engine never interprets it.
    type Conclusion;

    /// Gathers the facts for one subject. Infallible: absence is a fact, not a score.
    fn collect(&self) -> Brief;

    /// The invariants declared for this domain, in evaluation order.
    fn invariants(&self) -> &[Invariant<Self::Conclusion>];

    /// Reasons within the declared invariants; it never decides whether they apply.
    fn judge(&self, brief: &Brief) -> Judgement<Self::Conclusion>;
}

/// The engine's operating mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Quiet cases are judged; tense cases follow [`OnAbstain`].
    Deterministic,
    /// Quiet cases are deterministic; tense cases need a judgement provider.
    Reason,
    /// As [`Mode::Reason`], with a provider allowed to propose inside the band.
    ReasonArbitrate,
}

impl Mode {
    /// Stable name used in logs and errors.
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Deterministic => "deterministic",
            Mode::Reason => "reason",
            Mode::ReasonArbitrate => "reason+arbitrate",
        }
    }
}

/// Why a decision could not produce a verdict or a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionError {
    /// The judgement provider ran and failed; no verdict is fabricated.
    ProviderFailed {
        /// The provider's failure detail.
        message: String,
    },
    /// A judgement returned an empty rationale; no verdict is fabricated.
    EmptyRationale {
        /// The subject whose judgement was unexplained.
        subject: String,
    },
}

impl fmt::Display for DecisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecisionError::ProviderFailed { message } => {
                write!(f, "the judgement provider failed: {message}")
            }
            DecisionError::EmptyRationale { subject } => {
                write!(f, "the verdict for `{subject}` has an empty rationale")
            }
        }
    }
}

impl std::error::Error for DecisionError {}

/// Runs one decision with no provider: collect, enforce, judge, record.
///
/// A hard invariant's conclusion, confidence and undo action replace the
/// judgement's; the rationale says the law forced it. A tense brief follows
/// [`DecisionPolicy::on_abstain`]: a task (recorded) or an accept-with-flag
/// verdict. The recorder is called exactly once.
pub fn decide<D, R>(
    domain: &D,
    policy: DecisionPolicy,
    recorder: &mut R,
) -> Result<DecisionOutcome<D::Conclusion>, DecisionError>
where
    D: DecisionDomain,
    R: Recorder<D::Conclusion>,
{
    decide_with_provider(domain, policy, &NoProvider, recorder)
}

/// Runs one decision with an injected provider.
///
/// Order: collect → enforce invariants (hard laws win regardless of tension) →
/// tension policy → judgement → record. The provider is consulted only for a
/// tense brief with no hard invariant and a reasoning mode.
pub fn decide_with_provider<D, R, P>(
    domain: &D,
    policy: DecisionPolicy,
    provider: &P,
    recorder: &mut R,
) -> Result<DecisionOutcome<D::Conclusion>, DecisionError>
where
    D: DecisionDomain,
    R: Recorder<D::Conclusion>,
    P: JudgeProvider<D::Conclusion>,
{
    let brief = domain.collect();
    let (applied, forced) = enforce_invariants(domain, &brief);

    // A hard law is above the tension gate and above the provider. Its own
    // rationale is enough; an empty judgement rationale cannot suppress it.
    if let Some(forced) = forced {
        let judgement = domain.judge(&brief);
        let rationale = forced_rationale(&forced, &judgement.rationale);
        let verdict = Verdict {
            subject: brief.subject.clone(),
            conclusion: forced.hit.conclusion,
            confidence: Confidence::Certain,
            sources: brief.sources(),
            rationale,
            invariants_applied: applied,
            reversible_by: forced.hit.reversible_by,
            flags: Vec::new(),
        };
        recorder.record_verdict(&verdict);
        return Ok(DecisionOutcome::Verdict(verdict));
    }

    if brief.tension.is_tense() {
        let tension_reason = brief
            .tension
            .reason()
            .unwrap_or("tense evidence")
            .to_string();
        match policy.mode {
            Mode::Deterministic => match policy.on_abstain {
                OnAbstain::Task | OnAbstain::Ask => {
                    return record_task(
                        &brief,
                        applied,
                        policy.on_abstain,
                        tension_reason,
                        recorder,
                    );
                }
                OnAbstain::AcceptWithFlag => {
                    let verdict = accept_with_flag(domain, &brief, applied, tension_reason)?;
                    recorder.record_verdict(&verdict);
                    return Ok(DecisionOutcome::Verdict(verdict));
                }
            },
            Mode::Reason | Mode::ReasonArbitrate => match provider.judge(&brief) {
                Ok(judgement) => {
                    let verdict = verdict_from_judgement(&brief, judgement, applied)?;
                    recorder.record_verdict(&verdict);
                    return Ok(DecisionOutcome::Verdict(verdict));
                }
                Err(ProviderError::Unavailable) => match policy.on_abstain {
                    OnAbstain::Task | OnAbstain::Ask => {
                        return record_task(
                            &brief,
                            applied,
                            policy.on_abstain,
                            format!("{tension_reason} (provider unavailable)"),
                            recorder,
                        );
                    }
                    OnAbstain::AcceptWithFlag => {
                        let verdict = accept_with_flag(
                            domain,
                            &brief,
                            applied,
                            format!("{tension_reason} (provider unavailable)"),
                        )?;
                        recorder.record_verdict(&verdict);
                        return Ok(DecisionOutcome::Verdict(verdict));
                    }
                },
                Err(ProviderError::Failed(message)) => {
                    return Err(DecisionError::ProviderFailed { message });
                }
            },
        }
    }

    let judgement = domain.judge(&brief);
    let verdict = verdict_from_judgement(&brief, judgement, applied)?;
    recorder.record_verdict(&verdict);
    Ok(DecisionOutcome::Verdict(verdict))
}

/// A hard invariant that fired, kept for the forced verdict.
struct Forced<C> {
    id: &'static str,
    rationale: &'static str,
    hit: HardHit<C>,
}

/// Evaluates every declared invariant once, in declaration order.
fn enforce_invariants<D: DecisionDomain>(
    domain: &D,
    brief: &Brief,
) -> (Vec<AppliedInvariant>, Option<Forced<D::Conclusion>>) {
    let mut applied = Vec::new();
    let mut forced = None;
    for invariant in domain.invariants() {
        match &invariant.kind {
            InvariantKind::Hard(check) => {
                let Some(hit) = check(brief) else {
                    continue;
                };
                let is_forced = forced.is_none();
                applied.push(AppliedInvariant {
                    id: invariant.id,
                    severity: Severity::Hard,
                    rationale: invariant.rationale,
                    detail: hit.detail.clone(),
                    forced: is_forced,
                });
                if is_forced {
                    forced = Some(Forced {
                        id: invariant.id,
                        rationale: invariant.rationale,
                        hit,
                    });
                }
            }
            InvariantKind::Advisory(check) => {
                for detail in check(brief) {
                    applied.push(AppliedInvariant {
                        id: invariant.id,
                        severity: Severity::Advisory,
                        rationale: invariant.rationale,
                        detail,
                        forced: false,
                    });
                }
            }
        }
    }
    (applied, forced)
}

/// Builds a verdict from a judgement, rejecting an empty rationale.
fn verdict_from_judgement<C>(
    brief: &Brief,
    judgement: Judgement<C>,
    applied: Vec<AppliedInvariant>,
) -> Result<Verdict<C>, DecisionError> {
    if judgement.rationale.trim().is_empty() {
        return Err(DecisionError::EmptyRationale {
            subject: brief.subject.clone(),
        });
    }
    Ok(Verdict {
        subject: brief.subject.clone(),
        conclusion: judgement.conclusion,
        confidence: judgement.confidence,
        sources: brief.sources(),
        rationale: judgement.rationale,
        invariants_applied: applied,
        reversible_by: judgement.reversible_by,
        flags: Vec::new(),
    })
}

/// Accepts the deterministic judgement on a tense brief, with a flag.
fn accept_with_flag<D: DecisionDomain>(
    domain: &D,
    brief: &Brief,
    applied: Vec<AppliedInvariant>,
    reason: String,
) -> Result<Verdict<D::Conclusion>, DecisionError> {
    let judgement = domain.judge(brief);
    let mut verdict = verdict_from_judgement(brief, judgement, applied)?;
    verdict.flags.push(format!("accepted_with_flag: {reason}"));
    Ok(verdict)
}

/// Records and returns a task.
fn record_task<C, R>(
    brief: &Brief,
    applied: Vec<AppliedInvariant>,
    policy: OnAbstain,
    reason: String,
    recorder: &mut R,
) -> Result<DecisionOutcome<C>, DecisionError>
where
    R: Recorder<C>,
{
    let task = Task {
        subject: brief.subject.clone(),
        brief: brief.clone(),
        reason,
        policy,
        sources: brief.sources(),
        invariants_applied: applied,
    };
    recorder.record_task(&task);
    Ok(DecisionOutcome::Task(task))
}

/// The forced verdict's rationale. The judgement's own rationale is included
/// only when it exists; a hard law never depends on it.
fn forced_rationale<C>(forced: &Forced<C>, judgement_rationale: &str) -> String {
    if judgement_rationale.trim().is_empty() {
        format!(
            "Invariant `{}` forced the conclusion: {}. {}",
            forced.id, forced.hit.detail, forced.rationale
        )
    } else {
        format!(
            "Invariant `{}` forced the conclusion: {}. The judgement's proposal was overridden. \
             {} Judgement rationale: {}",
            forced.id, forced.hit.detail, forced.rationale, judgement_rationale
        )
    }
}
