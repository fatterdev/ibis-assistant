//! Project identity: boot resolution (WQ-10 `T2.3`), the WQ-13 continuation
//! judgement (B5) and the recorded resolution surface (B6.2 split).
//!
//! The boot resolves one semantic `key` per configured project with the spec
//! §3.5 priority (explicit key → configured URL → `origin` remote → folder
//! fallback), stores it in `ProjectConfig.key` for the lifetime of the process
//! and runs the H3 preflight:
//!
//! - two clones of the same repository share one key (merge);
//! - two same-named repositories with different remotes get different keys;
//! - an explicit key claimed by two different remotes is **refused** (the
//!   later project is re-keyed to its folder name with a warning) instead of
//!   silently fusing two projects' memory.
//!
//! WQ-13 wave A: identity is the first `DecisionDomain`. The collector gathers
//! the raw facts (display name, folder, explicit key, configured URL, `origin`
//! remote); the deterministic judgement applies the priority; the
//! `SameKeyDifferentRemote` law forces the folder fallback even when a
//! judgement would propose the shared key. The preflight conflicts are fed
//! back through the engine so every verdict — including the refused key — is
//! recorded.
//!
//! WQ-13 B5 added the store-backed continuation judgement and the
//! `memory_reflect` adapter. B6.2 split the file into `project` (A0),
//! `continuation` (B5 domain), `recorder` (task buffer + identity memory) and
//! `resolve` (resolution + CLI) without changing behaviour.

mod continuation;
mod project;
mod recorder;
mod resolve;

pub use continuation::{
    collect_continuation_facts, decide_continuation, decide_continuation_with,
    deterministic_repo_id, AncestryOverlap, ContinuationCandidate, ContinuationConclusion,
    ContinuationDecision, ContinuationDomain, ContinuationFacts, ContinuationJudge,
    ContinuationJudgeRecord, ContinuationSighting, GitOldRemoteProbe, LayoutComparison, NoProbe,
    OldRemoteProbe, OldRemoteReachability, TreeOverlap,
};
pub use recorder::ContinuationRecorder;
pub use resolve::{
    apply_continuation, create_fork_repo, resolve_identity_task, run_identity_cli,
    undo_identity_decision, ContinuationOutcome, IdentityUndoReport, ResolutionReport,
    IDENTITY_CONTINUED_EVENT, IDENTITY_CONTINUED_UNDONE_EVENT, IDENTITY_FORKED_EVENT,
};

pub(crate) use recorder::{
    declaration_decision_key, write_declaration_identity_memory, write_identity_memory,
};

use ibis_core::config::Config;
use ibis_git::project::ProjectKeySource;

/// One resolved project identity (boot diagnostics + tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectIdentity {
    pub name: String,
    pub key: String,
    pub source: ProjectKeySource,
    pub semantic: bool,
    /// Normalized remote when one was available (`host/org/repo`).
    pub remote: String,
}

/// Resolves every configured project key in place and returns the identities.
///
/// Conflicts are logged under the `project_key` target. A hard collision
/// (`SameKeyDifferentRemote`) re-keys the later project to its folder name so
/// the boot never fuses two repositories; the other conflict kinds are
/// warnings (a split is visible but not destructive).
pub fn resolve_config_identities(cfg: &mut Config) -> Vec<ProjectIdentity> {
    let mut recorder = project::TracingRecorder;
    project::resolve_config_identities_with(cfg, &mut recorder)
}
