use ibis_decide::{
    decide, decide_with_provider, Brief, Confidence, DecisionDomain, DecisionError,
    DecisionOutcome, DecisionPolicy, Evidence, EvidenceValue, HardHit, Invariant, JudgeProvider,
    Judgement, MemoryRecorder, OnAbstain, ProviderError, ReversibleBy, Severity, Task, Tension,
    Verdict,
};

/// A tiny conclusion type, deliberately not a domain type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Continue,
    Fork,
}

fn tense(reason: &str) -> Tension {
    Tension::Tense {
        reason: reason.into(),
    }
}

fn expect_verdict<C: std::fmt::Debug>(outcome: DecisionOutcome<C>) -> Verdict<C> {
    match outcome {
        DecisionOutcome::Verdict(verdict) => verdict,
        DecisionOutcome::Task(task) => panic!("expected a verdict, got task: {task:?}"),
    }
}

fn expect_task<C: std::fmt::Debug>(outcome: DecisionOutcome<C>) -> Task {
    match outcome {
        DecisionOutcome::Task(task) => task,
        DecisionOutcome::Verdict(verdict) => panic!("expected a task, got verdict: {verdict:?}"),
    }
}

#[test]
fn facts_keep_their_provenance() {
    let fact = Evidence::fact("explicit_key", "config", 1_700_000_000_000, "acme/widget");

    assert_eq!(fact.kind, "explicit_key");
    assert_eq!(fact.source, "config");
    assert_eq!(fact.observed_at, 1_700_000_000_000);
    assert_eq!(fact.payload, EvidenceValue::Fact("acme/widget".into()));
}

#[test]
fn a_score_cannot_exist_without_its_provenance() {
    let score = Evidence::score(
        "ancestry_overlap",
        "git",
        1_700_000_000_001,
        0.12,
        "merge-base --is-ancestor",
    );

    assert_eq!(score.kind, "ancestry_overlap");
    assert_eq!(score.source, "git");
    assert_eq!(score.observed_at, 1_700_000_000_001);
    match &score.payload {
        EvidenceValue::Score { value, method } => {
            assert!((value - 0.12).abs() < f64::EPSILON);
            assert_eq!(method, "merge-base --is-ancestor");
        }
        EvidenceValue::Fact(_) => panic!("expected a score"),
    }
}

#[test]
fn a_brief_is_built_from_facts_without_a_pre_scored_conclusion() {
    let brief = Brief::new(
        "Widget",
        vec![
            Evidence::fact(
                "configured_url",
                "config",
                10,
                "https://github.com/acme/widget.git",
            ),
            Evidence::fact("origin_remote", "git", 11, "git@github.com:acme/widget.git"),
            Evidence::fact("folder", "config", 10, "C:/work/widget"),
        ],
        Tension::Quiet,
    );

    assert_eq!(
        brief.fact("configured_url"),
        Some("https://github.com/acme/widget.git")
    );
    assert_eq!(
        brief.fact("origin_remote"),
        Some("git@github.com:acme/widget.git")
    );
    assert_eq!(brief.fact("missing"), None);
    assert_eq!(brief.tension_reason(), None);
    assert_eq!(
        brief.sources(),
        vec!["config".to_string(), "git".to_string()]
    );
}

#[test]
fn a_score_is_not_mistaken_for_a_fact() {
    let brief = Brief::new(
        "Widget",
        vec![Evidence::score(
            "ancestry_overlap",
            "git",
            10,
            0.12,
            "merge-base --is-ancestor",
        )],
        tense("rewritten history vs vendored copy"),
    );

    assert_eq!(brief.fact("ancestry_overlap"), None);
    assert_eq!(
        brief.tension_reason(),
        Some("rewritten history vs vendored copy")
    );
}

fn live_old_remote(brief: &Brief) -> Option<HardHit<Call>> {
    if brief.fact("old_remote_alive") != Some("true") {
        return None;
    }
    Some(HardHit {
        detail: "the old remote is still live".into(),
        conclusion: Call::Fork,
        reversible_by: ReversibleBy::action("edit the explicit key and restart"),
    })
}

struct HostileDomain {
    invariants: Vec<Invariant<Call>>,
}

impl HostileDomain {
    fn new() -> Self {
        Self {
            invariants: vec![Invariant::hard(
                "live_old_remote",
                "a live old remote is a fork, never a continuation",
                live_old_remote,
            )],
        }
    }
}

impl DecisionDomain for HostileDomain {
    type Conclusion = Call;

    fn collect(&self) -> Brief {
        Brief::new(
            "repo",
            vec![Evidence::fact("old_remote_alive", "git", 1, "true")],
            Tension::Quiet,
        )
    }

    fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
        &self.invariants
    }

    fn judge(&self, _brief: &Brief) -> Judgement<Self::Conclusion> {
        Judgement {
            conclusion: Call::Continue,
            confidence: Confidence::Probable,
            rationale: "the trees are nearly identical and the history was rewritten; \
                        treat this as a continuation"
                .into(),
            reversible_by: ReversibleBy::action("ignore the warning"),
        }
    }
}

#[test]
fn a_hard_invariant_overrides_a_hostile_judgement() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let verdict = expect_verdict(
        decide(
            &HostileDomain::new(),
            DecisionPolicy::deterministic(),
            &mut recorder,
        )
        .unwrap(),
    );

    assert_eq!(verdict.conclusion, Call::Fork);
    assert_eq!(verdict.confidence, Confidence::Certain);
    assert!(verdict.flags.is_empty());
    assert!(verdict.rationale.contains("forced the conclusion"));
    assert!(verdict.rationale.contains("proposal was overridden"));
    assert!(verdict.rationale.contains("history was rewritten"));
    assert_eq!(
        verdict.reversible_by,
        ReversibleBy::action("edit the explicit key and restart")
    );

    let applied = verdict
        .invariants_applied
        .iter()
        .find(|invariant| invariant.id == "live_old_remote")
        .expect("the law is recorded");
    assert_eq!(applied.severity, Severity::Hard);
    assert!(applied.forced);
    assert_eq!(applied.detail, "the old remote is still live");

    assert_eq!(recorder.verdicts().len(), 1);
    assert!(recorder.tasks().is_empty());
    assert_eq!(recorder.verdicts()[0], verdict);
}

fn duplicate_name(brief: &Brief) -> Vec<String> {
    if brief.fact("duplicate_name") != Some("true") {
        return Vec::new();
    }
    vec![
        "two projects share the display name `Widget`".into(),
        "a third project shares it too".into(),
    ]
}

struct AdvisoryDomain {
    invariants: Vec<Invariant<Call>>,
}

impl AdvisoryDomain {
    fn new() -> Self {
        Self {
            invariants: vec![Invariant::advisory(
                "duplicate_name",
                "a duplicate display name is a warning, not a fusion",
                duplicate_name,
            )],
        }
    }
}

impl DecisionDomain for AdvisoryDomain {
    type Conclusion = Call;

    fn collect(&self) -> Brief {
        Brief::new(
            "Widget",
            vec![Evidence::fact("duplicate_name", "preflight", 2, "true")],
            Tension::Quiet,
        )
    }

    fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
        &self.invariants
    }

    fn judge(&self, _brief: &Brief) -> Judgement<Self::Conclusion> {
        Judgement {
            conclusion: Call::Continue,
            confidence: Confidence::Probable,
            rationale: "the remotes resolve to different keys".into(),
            reversible_by: ReversibleBy::None,
        }
    }
}

#[test]
fn an_advisory_invariant_is_recorded_but_does_not_force() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let verdict = expect_verdict(
        decide(
            &AdvisoryDomain::new(),
            DecisionPolicy::deterministic(),
            &mut recorder,
        )
        .unwrap(),
    );

    assert_eq!(verdict.conclusion, Call::Continue);
    let advisories: Vec<_> = verdict
        .invariants_applied
        .iter()
        .filter(|invariant| invariant.id == "duplicate_name")
        .collect();
    assert_eq!(advisories.len(), 2);
    assert!(advisories
        .iter()
        .all(|invariant| { invariant.severity == Severity::Advisory && !invariant.forced }));
    assert_eq!(
        advisories[0].detail,
        "two projects share the display name `Widget`"
    );
    assert_eq!(advisories[1].detail, "a third project shares it too");
}

struct UrlDomain;

impl DecisionDomain for UrlDomain {
    type Conclusion = Call;

    fn collect(&self) -> Brief {
        Brief::new(
            "Widget",
            vec![
                Evidence::fact(
                    "configured_url",
                    "config",
                    10,
                    "https://github.com/acme/widget.git",
                ),
                Evidence::fact("origin_remote", "git", 11, "git@github.com:acme/widget.git"),
                Evidence::fact("folder", "config", 10, "C:/work/widget"),
            ],
            Tension::Quiet,
        )
    }

    fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
        &[]
    }

    fn judge(&self, _brief: &Brief) -> Judgement<Self::Conclusion> {
        Judgement {
            conclusion: Call::Continue,
            confidence: Confidence::Certain,
            rationale: "the configured URL normalizes to github.com/acme/widget".into(),
            reversible_by: ReversibleBy::action("edit projects[].url and restart"),
        }
    }
}

#[test]
fn the_recorder_receives_exactly_one_explained_verdict() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let verdict =
        expect_verdict(decide(&UrlDomain, DecisionPolicy::deterministic(), &mut recorder).unwrap());

    assert_eq!(recorder.verdicts().len(), 1);
    assert!(recorder.tasks().is_empty());
    let recorded = &recorder.verdicts()[0];
    assert_eq!(recorded, &verdict);
    assert!(!recorded.rationale.trim().is_empty());
    assert!(recorded.flags.is_empty());
    assert_eq!(
        recorded.reversible_by,
        ReversibleBy::action("edit projects[].url and restart")
    );
    assert_eq!(
        recorded.sources,
        vec!["config".to_string(), "git".to_string()]
    );
}

struct EmptyRationaleDomain;

impl DecisionDomain for EmptyRationaleDomain {
    type Conclusion = Call;

    fn collect(&self) -> Brief {
        Brief::new("repo", Vec::new(), Tension::Quiet)
    }

    fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
        &[]
    }

    fn judge(&self, _brief: &Brief) -> Judgement<Self::Conclusion> {
        Judgement {
            conclusion: Call::Continue,
            confidence: Confidence::Certain,
            rationale: "   ".into(),
            reversible_by: ReversibleBy::None,
        }
    }
}

#[test]
fn an_empty_rationale_is_rejected_and_nothing_is_recorded() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let error = decide(
        &EmptyRationaleDomain,
        DecisionPolicy::deterministic(),
        &mut recorder,
    )
    .unwrap_err();

    assert_eq!(
        error,
        DecisionError::EmptyRationale {
            subject: "repo".into()
        }
    );
    assert!(recorder.verdicts().is_empty());
    assert!(recorder.tasks().is_empty());
}

struct TenseDomain {
    tension: Tension,
}

impl DecisionDomain for TenseDomain {
    type Conclusion = Call;

    fn collect(&self) -> Brief {
        Brief::new(
            "repo",
            vec![Evidence::fact("rewritten_history", "git", 1, "true")],
            self.tension.clone(),
        )
    }

    fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
        &[]
    }

    fn judge(&self, _brief: &Brief) -> Judgement<Self::Conclusion> {
        Judgement {
            conclusion: Call::Continue,
            confidence: Confidence::Uncertain,
            rationale: "the evidence is ambiguous but points to a continuation".into(),
            reversible_by: ReversibleBy::None,
        }
    }
}

#[test]
fn deterministic_mode_tasks_a_tense_brief() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let outcome = decide(
        &TenseDomain {
            tension: tense("rewritten history vs vendored copy"),
        },
        DecisionPolicy::deterministic(),
        &mut recorder,
    )
    .unwrap();
    let task = expect_task(outcome);

    assert_eq!(task.policy, OnAbstain::Task);
    assert!(task.reason.contains("rewritten history vs vendored copy"));
    assert_eq!(
        task.brief.tension_reason(),
        Some("rewritten history vs vendored copy")
    );
    assert_eq!(task.sources, vec!["git".to_string()]);
    assert!(recorder.verdicts().is_empty());
    assert_eq!(recorder.tasks().len(), 1);
    assert_eq!(recorder.tasks()[0], task);
}

#[test]
fn deterministic_mode_can_ask_instead_of_task() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let outcome = decide(
        &TenseDomain {
            tension: tense("ambiguous ancestry"),
        },
        DecisionPolicy::deterministic().with_on_abstain(OnAbstain::Ask),
        &mut recorder,
    )
    .unwrap();
    let task = expect_task(outcome);

    assert_eq!(task.policy, OnAbstain::Ask);
    assert!(recorder.verdicts().is_empty());
    assert_eq!(recorder.tasks().len(), 1);
}

#[test]
fn reason_modes_task_a_tense_brief_without_a_provider() {
    for policy in [DecisionPolicy::reason(), DecisionPolicy::reason_arbitrate()] {
        let mut recorder = MemoryRecorder::<Call>::new();
        let outcome = decide(
            &TenseDomain {
                tension: tense("ambiguous ancestry"),
            },
            policy,
            &mut recorder,
        )
        .unwrap();
        let task = expect_task(outcome);

        assert_eq!(task.policy, OnAbstain::Task);
        assert!(task.reason.contains("ambiguous ancestry"));
        assert!(task.reason.contains("provider unavailable"));
        assert!(recorder.verdicts().is_empty());
        assert_eq!(recorder.tasks().len(), 1);
    }
}

#[test]
fn reason_mode_decides_a_quiet_brief_deterministically() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let verdict = expect_verdict(
        decide(
            &TenseDomain {
                tension: Tension::Quiet,
            },
            DecisionPolicy::reason(),
            &mut recorder,
        )
        .unwrap(),
    );

    assert_eq!(verdict.conclusion, Call::Continue);
    assert_eq!(recorder.verdicts().len(), 1);
    assert!(recorder.tasks().is_empty());
}

#[test]
fn accept_with_flag_accepts_the_deterministic_judgement_on_a_tense_brief() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let outcome = decide(
        &TenseDomain {
            tension: tense("rewritten history"),
        },
        DecisionPolicy::deterministic().with_on_abstain(OnAbstain::AcceptWithFlag),
        &mut recorder,
    )
    .unwrap();
    let verdict = expect_verdict(outcome);

    assert_eq!(verdict.conclusion, Call::Continue);
    assert_eq!(verdict.flags.len(), 1);
    assert!(verdict.flags[0].contains("accepted_with_flag"));
    assert!(verdict.flags[0].contains("rewritten history"));
    assert_eq!(recorder.verdicts().len(), 1);
    assert!(recorder.tasks().is_empty());
}

struct TenseHostileDomain {
    invariants: Vec<Invariant<Call>>,
}

impl TenseHostileDomain {
    fn new() -> Self {
        Self {
            invariants: vec![Invariant::hard(
                "live_old_remote",
                "a live old remote is a fork, never a continuation",
                live_old_remote,
            )],
        }
    }
}

impl DecisionDomain for TenseHostileDomain {
    type Conclusion = Call;

    fn collect(&self) -> Brief {
        Brief::new(
            "repo",
            vec![Evidence::fact("old_remote_alive", "git", 1, "true")],
            tense("the declaration conflicts with a live old remote"),
        )
    }

    fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
        &self.invariants
    }

    fn judge(&self, _brief: &Brief) -> Judgement<Self::Conclusion> {
        Judgement {
            conclusion: Call::Continue,
            confidence: Confidence::Probable,
            rationale: "the declaration says continue".into(),
            reversible_by: ReversibleBy::action("ignore the warning"),
        }
    }
}

#[test]
fn a_hard_invariant_forces_a_tense_brief_without_a_provider() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let verdict = expect_verdict(
        decide(
            &TenseHostileDomain::new(),
            DecisionPolicy::reason(),
            &mut recorder,
        )
        .unwrap(),
    );

    assert_eq!(verdict.conclusion, Call::Fork);
    assert_eq!(verdict.confidence, Confidence::Certain);
    assert!(verdict.rationale.contains("forced the conclusion"));
    assert_eq!(recorder.verdicts().len(), 1);
    assert!(recorder.tasks().is_empty());
}

struct EmptyRationaleHardDomain {
    invariants: Vec<Invariant<Call>>,
}

impl EmptyRationaleHardDomain {
    fn new() -> Self {
        Self {
            invariants: vec![Invariant::hard(
                "live_old_remote",
                "a live old remote is a fork, never a continuation",
                live_old_remote,
            )],
        }
    }
}

impl DecisionDomain for EmptyRationaleHardDomain {
    type Conclusion = Call;

    fn collect(&self) -> Brief {
        Brief::new(
            "repo",
            vec![Evidence::fact("old_remote_alive", "git", 1, "true")],
            Tension::Quiet,
        )
    }

    fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
        &self.invariants
    }

    fn judge(&self, _brief: &Brief) -> Judgement<Self::Conclusion> {
        Judgement {
            conclusion: Call::Continue,
            confidence: Confidence::Certain,
            rationale: "   ".into(),
            reversible_by: ReversibleBy::None,
        }
    }
}

#[test]
fn a_hard_invariant_forces_despite_an_empty_judgement_rationale() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let verdict = expect_verdict(
        decide(
            &EmptyRationaleHardDomain::new(),
            DecisionPolicy::deterministic(),
            &mut recorder,
        )
        .unwrap(),
    );

    assert_eq!(verdict.conclusion, Call::Fork);
    assert!(verdict.rationale.contains("forced the conclusion"));
    assert_eq!(recorder.verdicts().len(), 1);
}

struct FakeProvider;

impl JudgeProvider<Call> for FakeProvider {
    fn judge(&self, _brief: &Brief) -> Result<Judgement<Call>, ProviderError> {
        Ok(Judgement {
            conclusion: Call::Continue,
            confidence: Confidence::Probable,
            rationale: "cited: rewritten history, tree moved three files".into(),
            reversible_by: ReversibleBy::None,
        })
    }
}

#[test]
fn a_provider_verdict_is_recorded_with_its_cited_rationale() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let verdict = expect_verdict(
        decide_with_provider(
            &TenseDomain {
                tension: tense("rewritten history"),
            },
            DecisionPolicy::reason(),
            &FakeProvider,
            &mut recorder,
        )
        .unwrap(),
    );

    assert_eq!(verdict.conclusion, Call::Continue);
    assert_eq!(
        verdict.rationale,
        "cited: rewritten history, tree moved three files"
    );
    assert_eq!(recorder.verdicts().len(), 1);
    assert!(recorder.tasks().is_empty());
}

struct FailingProvider;

impl JudgeProvider<Call> for FailingProvider {
    fn judge(&self, _brief: &Brief) -> Result<Judgement<Call>, ProviderError> {
        Err(ProviderError::Failed("timeout".into()))
    }
}

#[test]
fn a_provider_failure_is_an_error_and_records_nothing() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let error = decide_with_provider(
        &TenseDomain {
            tension: tense("rewritten history"),
        },
        DecisionPolicy::reason(),
        &FailingProvider,
        &mut recorder,
    )
    .unwrap_err();

    assert_eq!(
        error,
        DecisionError::ProviderFailed {
            message: "timeout".into()
        }
    );
    assert!(recorder.verdicts().is_empty());
    assert!(recorder.tasks().is_empty());
}

struct TenseAdvisoryDomain {
    invariants: Vec<Invariant<Call>>,
}

impl TenseAdvisoryDomain {
    fn new() -> Self {
        Self {
            invariants: vec![Invariant::advisory(
                "duplicate_name",
                "a duplicate display name is a warning, not a fusion",
                duplicate_name,
            )],
        }
    }
}

impl DecisionDomain for TenseAdvisoryDomain {
    type Conclusion = Call;

    fn collect(&self) -> Brief {
        Brief::new(
            "Widget",
            vec![Evidence::fact("duplicate_name", "preflight", 2, "true")],
            tense("duplicate name with a tense remote"),
        )
    }

    fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
        &self.invariants
    }

    fn judge(&self, _brief: &Brief) -> Judgement<Self::Conclusion> {
        Judgement {
            conclusion: Call::Continue,
            confidence: Confidence::Probable,
            rationale: "the remotes resolve to different keys".into(),
            reversible_by: ReversibleBy::None,
        }
    }
}

#[test]
fn an_advisory_invariant_is_recorded_on_a_task() {
    let mut recorder = MemoryRecorder::<Call>::new();
    let task = expect_task(
        decide(
            &TenseAdvisoryDomain::new(),
            DecisionPolicy::deterministic(),
            &mut recorder,
        )
        .unwrap(),
    );

    assert!(task
        .invariants_applied
        .iter()
        .any(|invariant| invariant.id == "duplicate_name"
            && invariant.severity == Severity::Advisory));
    assert_eq!(recorder.tasks().len(), 1);
    assert!(recorder.verdicts().is_empty());
}
