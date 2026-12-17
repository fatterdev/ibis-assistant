//! WQ-13 A0: the configuration identity domain — the spec §3.5 priority and
//! the H3 preflight, implemented as the first `DecisionDomain`.
//!
//! The key is additive: when the resolver has no better source it keeps the
//! legacy display-name identity, so existing stores and rows are untouched.

use ibis_core::config::{Config, ProjectConfig};
use ibis_decide::{
    decide, Brief, Confidence, DecisionDomain, DecisionOutcome, DecisionPolicy, Evidence, HardHit,
    Invariant, Judgement, Recorder, ReversibleBy, Task, Tension, Verdict,
};
use ibis_git::project::{
    normalize_remote_url, preflight_with_indices, read_origin_url, resolve_project_key,
    ProjectIdentityEntry, ProjectKey, ProjectKeyConflict, ProjectKeySource,
};

use super::ProjectIdentity;
/// The identity domain's conclusion: the chosen key and the source it came
/// from. The engine never interprets it; the runner maps it back to
/// [`ProjectIdentity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IdentityConclusion {
    key: String,
    source: ProjectKeySource,
}

/// Raw facts collected for one configured project.
///
/// The collector performs the only I/O of the domain (`git remote get-url
/// origin`) under the pre-extraction rule: `origin` is read only when the
/// configured URL is empty, otherwise it stays empty. Everything else is the
/// configuration exactly as written.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectFacts {
    name: String,
    folder: String,
    explicit: String,
    url: String,
    origin: String,
}

impl ProjectFacts {
    /// Collects the facts for one project, preserving the origin I/O rule.
    fn collect(project: &ProjectConfig) -> Self {
        let origin = if project.url.trim().is_empty() {
            read_origin_url(&project.working_repo_path).unwrap_or_default()
        } else {
            String::new()
        };
        Self {
            name: project.name.clone(),
            folder: project.working_repo_path.clone(),
            explicit: project.key.clone(),
            url: project.url.clone(),
            origin,
        }
    }

    /// Applies the spec §3.5 priority to the raw facts.
    fn resolve(&self) -> ProjectKey {
        resolve_project_key(
            &self.name,
            &self.explicit,
            &self.url,
            &self.origin,
            &self.folder,
        )
    }
}

/// The undo action for a refused semantic key.
const REFUSED_KEY_ACTION: &str =
    "give the later project an explicit key or remove it from the configuration, then restart";

/// The undo action for a normally resolved key.
const RESOLVED_KEY_ACTION: &str =
    "edit projects[].key or projects[].url (or the origin remote) and restart";

/// The identity domain for one project.
///
/// `conflict` is set only when the engine is re-run for the later project of a
/// preflight conflict, so the hard law can fire for that project alone.
struct IdentityDomain {
    facts: ProjectFacts,
    conflict: Option<ProjectKeyConflict>,
    invariants: Vec<Invariant<IdentityConclusion>>,
}

impl IdentityDomain {
    fn new(facts: ProjectFacts, conflict: Option<ProjectKeyConflict>) -> Self {
        Self {
            facts,
            conflict,
            invariants: vec![
                Invariant::hard(
                    "same_key_different_remote",
                    "two different remotes must never share one key; the later project falls \
                     back to its folder name",
                    same_key_different_remote,
                ),
                Invariant::advisory(
                    "duplicate_name",
                    "a duplicate display name is visible but does not force a key",
                    duplicate_name,
                ),
                Invariant::advisory(
                    "same_remote_different_key",
                    "one remote resolving to two keys is a split, surfaced but not fused",
                    same_remote_different_key,
                ),
            ],
        }
    }
}

impl DecisionDomain for IdentityDomain {
    type Conclusion = IdentityConclusion;

    fn collect(&self) -> Brief {
        let observed_at = observed_at();
        let facts = &self.facts;
        let mut evidence = vec![
            Evidence::fact("display_name", "config", observed_at, facts.name.as_str()),
            Evidence::fact("folder", "config", observed_at, facts.folder.as_str()),
            Evidence::fact(
                "explicit_key",
                "config",
                observed_at,
                facts.explicit.as_str(),
            ),
            Evidence::fact("configured_url", "config", observed_at, facts.url.as_str()),
            Evidence::fact("origin_remote", "git", observed_at, facts.origin.as_str()),
        ];
        if let Some(conflict) = &self.conflict {
            evidence.push(Evidence::fact(
                conflict_kind(conflict),
                "preflight",
                observed_at,
                conflict.to_string(),
            ));
        }
        Brief::new(facts.name.clone(), evidence, Tension::Quiet)
    }

    fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
        &self.invariants
    }

    fn judge(&self, brief: &Brief) -> Judgement<Self::Conclusion> {
        // The current behaviour for a refused key: the later project falls
        // back to its folder. The hard invariant below makes this
        // non-negotiable; a hostile judgement cannot merge the keys.
        if let Some(conflict) = brief.fact("same_key_different_remote") {
            let key = folder_key(
                brief.fact("folder").unwrap_or_default(),
                brief.fact("display_name").unwrap_or_default(),
            );
            return Judgement {
                conclusion: IdentityConclusion {
                    key: key.clone(),
                    source: ProjectKeySource::Folder,
                },
                confidence: Confidence::Certain,
                rationale: format!(
                    "the key is claimed by two different remotes ({conflict}); the later \
                     project falls back to `{key}` from its folder"
                ),
                reversible_by: ReversibleBy::action(REFUSED_KEY_ACTION),
            };
        }

        let resolved = self.facts.resolve();
        let confidence = if resolved.warning.is_some() {
            Confidence::Uncertain
        } else {
            Confidence::Certain
        };
        let rationale = match (&resolved.warning, resolved.source) {
            (Some(warning), _) => {
                format!("the folder fallback produced `{}`; {warning}", resolved.key)
            }
            (None, ProjectKeySource::Explicit) => format!(
                "the explicit key `{}` wins over the configured URL and the origin remote",
                resolved.key
            ),
            (None, ProjectKeySource::Url) => format!(
                "the configured URL normalizes to `{}`, ahead of the origin remote and the \
                 folder",
                resolved.key
            ),
            (None, ProjectKeySource::Remote) => format!(
                "the origin remote normalizes to `{}` (no explicit key or configured URL)",
                resolved.key
            ),
            (None, ProjectKeySource::Folder) => {
                format!("the folder fallback produced `{}`", resolved.key)
            }
        };
        Judgement {
            conclusion: IdentityConclusion {
                key: resolved.key,
                source: resolved.source,
            },
            confidence,
            rationale,
            reversible_by: ReversibleBy::action(RESOLVED_KEY_ACTION),
        }
    }
}

/// The law that refuses a semantic key claimed by two different remotes.
fn same_key_different_remote(brief: &Brief) -> Option<HardHit<IdentityConclusion>> {
    let detail = brief.fact("same_key_different_remote")?;
    Some(HardHit {
        detail: detail.to_string(),
        conclusion: IdentityConclusion {
            key: folder_key(
                brief.fact("folder").unwrap_or_default(),
                brief.fact("display_name").unwrap_or_default(),
            ),
            source: ProjectKeySource::Folder,
        },
        reversible_by: ReversibleBy::action(REFUSED_KEY_ACTION),
    })
}

/// Advisory: a duplicate display name never forces a key.
fn duplicate_name(brief: &Brief) -> Vec<String> {
    brief
        .fact("duplicate_name")
        .map(str::to_string)
        .into_iter()
        .collect()
}

/// Advisory: one remote resolving to two keys is a split, not a fusion.
fn same_remote_different_key(brief: &Brief) -> Vec<String> {
    brief
        .fact("same_remote_different_key")
        .map(str::to_string)
        .into_iter()
        .collect()
}

/// The brief fact kind that carries a preflight conflict's `Display` text.
fn conflict_kind(conflict: &ProjectKeyConflict) -> &'static str {
    match conflict {
        ProjectKeyConflict::SameKeyDifferentRemote { .. } => "same_key_different_remote",
        ProjectKeyConflict::DuplicateName { .. } => "duplicate_name",
        ProjectKeyConflict::SameRemoteDifferentKey { .. } => "same_remote_different_key",
    }
}

/// Milliseconds since the Unix epoch, supplied to the evidence.
pub(crate) fn observed_at() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

/// Production recorder: one debug event per verdict under the existing
/// `project_key` target. It never replaces the `project_key_resolved`,
/// warning, conflict or `project_key_conflict_refused` events.
pub(crate) struct TracingRecorder;

impl Recorder<IdentityConclusion> for TracingRecorder {
    fn record_verdict(&mut self, verdict: &Verdict<IdentityConclusion>) {
        let forced_by = verdict
            .invariants_applied
            .iter()
            .find(|invariant| invariant.forced)
            .map(|invariant| invariant.id)
            .unwrap_or("none");
        tracing::debug!(
            target: "project_key",
            subject = %verdict.subject,
            key = %verdict.conclusion.key,
            source = verdict.conclusion.source.as_str(),
            confidence = confidence_name(verdict.confidence),
            forced_by,
            flags = ?verdict.flags,
            rationale = %verdict.rationale,
            reversible_by = ?verdict.reversible_by,
            "project_key_decision"
        );
    }

    fn record_task(&mut self, task: &Task) {
        tracing::debug!(
            target: "project_key",
            subject = %task.subject,
            policy = task.policy.as_str(),
            reason = %task.reason,
            "project_key_task"
        );
    }
}

pub(crate) fn confidence_name(confidence: Confidence) -> &'static str {
    match confidence {
        Confidence::Certain => "certain",
        Confidence::Probable => "probable",
        Confidence::Uncertain => "uncertain",
    }
}

/// The testable resolution path: the same runner with any [`Recorder`].
pub(crate) fn resolve_config_identities_with<R: Recorder<IdentityConclusion>>(
    cfg: &mut Config,
    recorder: &mut R,
) -> Vec<ProjectIdentity> {
    let mut identities: Vec<ProjectIdentity> = Vec::with_capacity(cfg.projects.len());
    let mut facts: Vec<ProjectFacts> = Vec::with_capacity(cfg.projects.len());

    // Phase 1: resolve every project through the engine. The brief carries the
    // raw facts; the judgement applies the spec §3.5 priority.
    for project in cfg.projects.iter_mut() {
        let collected = ProjectFacts::collect(project);
        let resolved = collected.resolve();
        if let Some(warning) = &resolved.warning {
            tracing::warn!(target: "project_key", "{warning}");
        }
        let domain = IdentityDomain::new(collected.clone(), None);
        let conclusion = match decide(&domain, DecisionPolicy::deterministic(), recorder) {
            Ok(DecisionOutcome::Verdict(verdict)) => verdict.conclusion,
            Ok(DecisionOutcome::Task(task)) => {
                // Identity wave A briefs are quiet; a task here is a bug.
                tracing::error!(
                    target: "project_key",
                    "identity resolution abstained unexpectedly: {}",
                    task.reason
                );
                IdentityConclusion {
                    key: resolved.key.clone(),
                    source: resolved.source,
                }
            }
            Err(error) => {
                // Unreachable in practice: the judgement always explains
                // itself. Keep the pre-extraction behaviour rather than
                // aborting the boot.
                tracing::error!(target: "project_key", "{error}");
                IdentityConclusion {
                    key: resolved.key.clone(),
                    source: resolved.source,
                }
            }
        };
        if project.key.trim().is_empty() {
            project.key = conclusion.key.clone();
        }
        let semantic = conclusion.source.is_semantic();
        let normalized_remote = if conclusion.source == ProjectKeySource::Explicit {
            normalize_remote_url(&collected.url)
                .or_else(|| normalize_remote_url(&collected.origin))
                .unwrap_or_default()
        } else if semantic {
            conclusion.key.clone()
        } else {
            collected.origin.clone()
        };
        identities.push(ProjectIdentity {
            name: project.name.clone(),
            key: conclusion.key,
            source: conclusion.source,
            semantic,
            remote: normalized_remote,
        });
        tracing::info!(
            target: "project_key",
            project = %project.name,
            key = %project.key,
            source = conclusion.source.as_str(),
            semantic,
            "project_key_resolved"
        );
        facts.push(collected);
    }

    let entries: Vec<ProjectIdentityEntry> = identities
        .iter()
        .map(|identity| ProjectIdentityEntry {
            name: identity.name.clone(),
            key: identity.key.clone(),
            remote: identity.remote.clone(),
        })
        .collect();

    // Phase 2: preflight and apply the documented fallback. The conflict list
    // is computed once from the resolved entries (no re-preflight after a
    // re-key), in the same order as before.
    for (index, conflict) in preflight_with_indices(&entries) {
        match &conflict {
            ProjectKeyConflict::SameKeyDifferentRemote { key, .. } => {
                tracing::error!(target: "project_key", "{conflict}");
                // WQ-13 B1: the conflict already carries its own later-entry
                // index from `preflight_with_indices`; using it removes the
                // reverse display-name ambiguity (A0-20). When display names
                // repeat, the project that produced the conflict is the one
                // that falls back - never an arbitrary later project.
                let position = index;
                let collected = facts[position].clone();
                let domain = IdentityDomain::new(collected.clone(), Some(conflict.clone()));
                let fallback = match decide(&domain, DecisionPolicy::deterministic(), recorder) {
                    Ok(DecisionOutcome::Verdict(verdict)) => verdict.conclusion.key,
                    Ok(DecisionOutcome::Task(task)) => {
                        tracing::error!(
                            target: "project_key",
                            "identity conflict abstained unexpectedly: {}",
                            task.reason
                        );
                        folder_key(&collected.folder, &collected.name)
                    }
                    Err(error) => {
                        tracing::error!(target: "project_key", "{error}");
                        folder_key(&collected.folder, &collected.name)
                    }
                };
                tracing::error!(
                    target: "project_key",
                    project = %collected.name,
                    key = %key,
                    fallback = %fallback,
                    "project_key_conflict_refused"
                );
                cfg.projects[position].key = fallback.clone();
                if let Some(identity) = identities.get_mut(position) {
                    identity.key = fallback;
                    identity.source = ProjectKeySource::Folder;
                    identity.semantic = false;
                }
            }
            other => {
                tracing::warn!(target: "project_key", "{other}");
                // Advisory only: the engine records the conflict's `Display`
                // text and the verdict changes no key.
                let domain = IdentityDomain::new(facts[index].clone(), Some(other.clone()));
                match decide(&domain, DecisionPolicy::deterministic(), recorder) {
                    Ok(DecisionOutcome::Verdict(_)) => {}
                    Ok(DecisionOutcome::Task(task)) => {
                        tracing::error!(
                            target: "project_key",
                            "identity advisory abstained unexpectedly: {}",
                            task.reason
                        );
                    }
                    Err(error) => tracing::error!(target: "project_key", "{error}"),
                }
            }
        }
    }

    identities
}

/// Legacy fallback used when a hard conflict refuses the semantic key: the
/// folder basename, then the display name, then a stable `project` literal.
fn folder_key(folder: &str, name: &str) -> String {
    let folder = folder.trim().trim_end_matches(['/', '\\']);
    let base = std::path::Path::new(folder)
        .file_name()
        .map(|value| value.to_string_lossy().trim().to_string())
        .unwrap_or_default();
    if !base.is_empty() {
        return base;
    }
    let name = name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    "project".to_string()
}
#[cfg(test)]
mod tests {
    use super::*;
    use ibis_core::config::ProjectConfig;
    use ibis_decide::MemoryRecorder;
    use ibis_decide::Severity;

    use crate::identity::resolve_config_identities;
    fn config(projects: Vec<ProjectConfig>) -> Config {
        Config {
            projects,
            ..Default::default()
        }
    }

    fn project(name: &str, folder: &str, url: &str, key: &str) -> ProjectConfig {
        ProjectConfig {
            name: name.into(),
            key: key.into(),
            working_repo_path: folder.into(),
            url: url.into(),
            ..Default::default()
        }
    }

    #[test]
    fn two_clones_of_the_same_url_share_the_key() {
        let mut cfg = config(vec![
            project(
                "Widget",
                "C:/work/one",
                "https://github.com/acme/widget.git",
                "",
            ),
            project(
                "Widget",
                "C:/work/two",
                "git@github.com:acme/widget.git",
                "",
            ),
        ]);
        let identities = resolve_config_identities(&mut cfg);
        assert_eq!(identities.len(), 2);
        assert_eq!(identities[0].key, "github.com/acme/widget");
        assert_eq!(identities[1].key, "github.com/acme/widget");
        assert!(identities[0].semantic && identities[1].semantic);
    }

    #[test]
    fn same_name_different_remotes_stay_distinct() {
        let mut cfg = config(vec![
            project(
                "Widget",
                "C:/work/one",
                "https://github.com/acme/widget.git",
                "",
            ),
            project(
                "Widget",
                "C:/work/two",
                "https://github.com/other/widget.git",
                "",
            ),
        ]);
        let identities = resolve_config_identities(&mut cfg);
        assert_ne!(identities[0].key, identities[1].key);
        assert_eq!(identities[0].key, "github.com/acme/widget");
        assert_eq!(identities[1].key, "github.com/other/widget");
    }

    #[test]
    fn an_explicit_key_claimed_by_two_remotes_is_refused() {
        let mut cfg = config(vec![
            project(
                "one",
                "C:/work/one",
                "https://github.com/acme/widget.git",
                "acme/widget",
            ),
            project(
                "two",
                "C:/work/two",
                "https://github.com/other/widget.git",
                "acme/widget",
            ),
        ]);
        let identities = resolve_config_identities(&mut cfg);
        assert_eq!(identities[0].key, "acme/widget");
        assert_ne!(identities[1].key, "acme/widget");
        assert_eq!(identities[1].key, "two");
        assert!(!identities[1].semantic);
    }

    #[test]
    fn an_empty_key_falls_back_to_the_legacy_name() {
        let mut cfg = config(vec![project("legacy", "", "", "")]);
        let identities = resolve_config_identities(&mut cfg);
        assert_eq!(identities[0].key, "legacy");
        assert_eq!(identities[0].source, ProjectKeySource::Folder);
        assert!(!identities[0].semantic);
    }

    #[test]
    fn the_recorder_receives_the_refused_explicit_key_verdict() {
        let mut cfg = config(vec![
            project(
                "one",
                "C:/work/one",
                "https://github.com/acme/widget.git",
                "acme/widget",
            ),
            project(
                "two",
                "C:/work/two",
                "https://github.com/other/widget.git",
                "acme/widget",
            ),
        ]);
        let mut recorder = MemoryRecorder::<IdentityConclusion>::new();
        let identities = resolve_config_identities_with(&mut cfg, &mut recorder);

        assert_eq!(identities[1].key, "two");
        assert_eq!(identities[1].source, ProjectKeySource::Folder);
        assert!(!identities[1].semantic);
        assert_eq!(identities[1].remote, "github.com/other/widget");
        assert_eq!(cfg.projects[1].key, "two");

        let refused: Vec<_> = recorder
            .verdicts()
            .iter()
            .filter(|verdict| {
                verdict
                    .invariants_applied
                    .iter()
                    .any(|invariant| invariant.forced)
            })
            .collect();
        assert_eq!(refused.len(), 1, "exactly one verdict is forced");
        let verdict = refused[0];
        assert_eq!(verdict.subject, "two");
        assert_eq!(verdict.conclusion.key, "two");
        assert_eq!(verdict.conclusion.source, ProjectKeySource::Folder);
        assert!(
            verdict
                .rationale
                .contains("claimed by both `one` and `two`"),
            "the rationale names the conflict: {}",
            verdict.rationale
        );
        assert!(matches!(&verdict.reversible_by, ReversibleBy::Action(_)));

        let applied = verdict
            .invariants_applied
            .iter()
            .find(|invariant| invariant.id == "same_key_different_remote")
            .expect("the hard invariant is recorded");
        assert_eq!(applied.severity, Severity::Hard);
        assert!(applied.forced);
        assert!(applied.detail.contains("claimed by both `one` and `two`"));
    }
}
