//! WQ-13 A3 — identity parity gate.
//!
//! Every row of the A0 golden matrix
//! ([`docs/planning/2026-11-26-wq13-a0-baseline.md`](../../../docs/planning/2026-11-26-wq13-a0-baseline.md))
//! is pinned here as behaviour of the public boot entry point
//! [`ibis_server::identity::resolve_config_identities`], so a change in the
//! `ibis-decide` extraction (domain, judgement or runner) fails the gate.
//!
//! The rows are the *current* contract, quirks included: a changed row is a
//! stop condition, not a refactor opportunity. A0-20 was fixed in B1 and is
//! active; the A3 rename skeleton was rewritten in B5 as the pure
//! continuation-contract test (the live §7 assertions are in
//! `live_identity_continuation.rs`).
//!
//! Test names are prefixed `identity_` so `cargo test -p ibis-server identity`
//! runs them.

use std::sync::{Arc, Mutex, OnceLock};

use ibis_core::config::{Config, ProjectConfig};
use ibis_decide::{
    decide, decide_with_provider, Brief, Confidence, DecisionDomain, DecisionPolicy, Invariant,
    Judgement, MemoryRecorder, ReversibleBy,
};
use ibis_git::project::ProjectKeySource;
use ibis_server::identity::{
    resolve_config_identities, AncestryOverlap, ContinuationCandidate, ContinuationConclusion,
    ContinuationDomain, ContinuationFacts, ContinuationJudge, ContinuationJudgeRecord,
    ContinuationRecorder, LayoutComparison, OldRemoteReachability, TreeOverlap,
};

/// Serializes the capture window (buffer clear, closure, buffer read).
///
/// The original implementation installed a fresh subscriber with
/// `tracing::subscriber::with_default` per call. The dispatcher is thread-local,
/// but the callsite interest cache / global max level is process-wide: with the
/// default test parallelism, one test could rebuild the cache while another was
/// emitting, and a callsite (`project_key_conflict_refused`) could stay disabled
/// for the whole closure. A lock around `with_default` alone reduced but did
/// not eliminate the flake (10/30 failures observed). The fix is a **single
/// process-wide subscriber** installed once, plus a thread-id capture window:
/// the callsites are globally enabled at INFO, and only the thread that owns
/// the window writes into the buffer. The lock serializes the window.
static CAPTURE_LOCK: Mutex<()> = Mutex::new(());
static CAPTURE_THREAD: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);
static CAPTURE_BUF: OnceLock<SharedBuf> = OnceLock::new();

/// In-memory writer shared with the fmt subscriber (same pattern as
/// `tests/degraded_log_test.rs`). It only accepts events from the thread that
/// owns the current capture window, so tests that do not use `captured` (and
/// run concurrently) never pollute the log.
#[derive(Clone)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let current = std::thread::current().id();
        let matches = {
            let capture = CAPTURE_THREAD
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            capture.as_ref() == Some(&current)
        };
        if !matches {
            return Ok(buf.len());
        }
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_buffer() -> &'static SharedBuf {
    CAPTURE_BUF.get_or_init(|| {
        let buffer = SharedBuf(Arc::new(Mutex::new(Vec::new())));
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_target(true)
            .with_writer(move || writer.clone())
            .finish();
        if let Err(error) = tracing::subscriber::set_global_default(subscriber) {
            // The test binary owns the process; a pre-existing global
            // subscriber would make the capture silently empty. Fail loudly.
            panic!("identity_parity: cannot install the capture subscriber: {error}");
        }
        buffer
    })
}

/// Resets the capture window even when the closure panics.
struct CaptureWindow;

impl Drop for CaptureWindow {
    fn drop(&mut self) {
        *CAPTURE_THREAD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

/// Runs `f` under the process-wide INFO subscriber and returns both the value
/// and the log text emitted by the current thread during the window.
///
/// `with_target(true)` keeps the `project_key` target in the buffer: the A0 log
/// contract asserts the target, not only the message.
fn captured<T, F: FnOnce() -> T>(f: F) -> (T, String) {
    // A poisoned lock (a previous test panicked mid-capture) is recovered: the
    // buffer is cleared at the start of every window, so the next capture is
    // still valid.
    let _guard = CAPTURE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let buffer = capture_buffer();
    buffer
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
    *CAPTURE_THREAD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(std::thread::current().id());
    let _window = CaptureWindow;
    let value = f();
    let bytes = buffer
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    (
        value,
        String::from_utf8(bytes).expect("the capture is utf-8"),
    )
}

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

/// A real temporary git repository whose `origin` is set with
/// `git config remote.origin.url`.
///
/// `git config` (rather than `git remote add`) is used on purpose: it accepts
/// the deliberately invalid remotes the matrix needs. The production
/// `read_origin_url` shells out to `git remote get-url origin`, so the tests
/// below exercise the real collector path.
struct TempRepo {
    // Held for the whole test: dropping the guard deletes the directory.
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
}

impl TempRepo {
    fn with_origin(origin: &str) -> Self {
        let dir = tempfile::tempdir().expect("create a temporary directory");
        let path = dir.path().to_path_buf();
        run_git(&path, &["init", "-q"]);
        run_git(&path, &["config", "remote.origin.url", origin]);
        Self { _dir: dir, path }
    }

    fn path_str(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }
}

fn run_git(repo: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git must be on PATH");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A0-01 / A0-02 — two clones of the same repository share the key.
///
/// The configured URL is the source for both; the https and scp forms
/// normalize to the same `host/org/repo`, so the pair merges even though the
/// folders and URL forms differ.
#[test]
fn identity_a0_01_a0_02_two_clones_share_the_key() {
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
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities.len(), 2);
    assert_eq!(identities[0].key, "github.com/acme/widget");
    assert_eq!(identities[1].key, "github.com/acme/widget");
    assert_eq!(identities[0].key, identities[1].key);
    for identity in &identities {
        assert_eq!(identity.name, "Widget");
        assert_eq!(identity.source, ProjectKeySource::Url);
        assert!(identity.semantic);
        assert_eq!(identity.remote, "github.com/acme/widget");
    }
    assert_eq!(cfg.projects[0].key, "github.com/acme/widget");
    assert_eq!(cfg.projects[1].key, "github.com/acme/widget");

    // The resolved event carries the A0 fields.
    assert!(log.contains("project_key_resolved"), "log:\n{log}");
    // The fmt layer renders `&str` fields with their Debug quotes.
    assert!(log.contains(r#"source="url""#), "log:\n{log}");
    assert!(log.contains("semantic=true"), "log:\n{log}");
}

/// A0-03 / A0-04 — same display name, different remotes stay distinct.
#[test]
fn identity_a0_03_a0_04_same_name_different_remotes_stay_distinct() {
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
    for identity in &identities {
        assert_eq!(identity.source, ProjectKeySource::Url);
        assert!(identity.semantic);
    }
    assert_eq!(identities[0].remote, "github.com/acme/widget");
    assert_eq!(identities[1].remote, "github.com/other/widget");
}

/// A0-05 / A0-06 — an explicit key claimed by two remotes is refused.
///
/// The first project keeps the explicit key; the later project is re-keyed to
/// its folder basename, its source becomes `Folder` (non-semantic), and its
/// `remote` field keeps the normalized URL it had before the re-key.
#[test]
fn identity_a0_05_a0_06_explicit_key_claimed_twice_is_refused() {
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
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities[0].key, "acme/widget");
    assert_eq!(identities[0].source, ProjectKeySource::Explicit);
    assert!(identities[0].semantic);
    assert_eq!(identities[0].remote, "github.com/acme/widget");

    assert_eq!(identities[1].key, "two");
    assert_eq!(identities[1].source, ProjectKeySource::Folder);
    assert!(!identities[1].semantic);
    // Quirk (A0 §6.3): the re-key does not rewrite the remote field.
    assert_eq!(identities[1].remote, "github.com/other/widget");
    assert_eq!(cfg.projects[1].key, "two");

    // The conflict error and the refused-key event are both emitted.
    assert!(
        log.contains(
            "project key `acme/widget` is claimed by both `one` and `two` with different \
             remotes; refusing the silent merge"
        ),
        "conflict error missing:\n{log}"
    );
    assert!(
        log.contains("project_key_conflict_refused"),
        "refused-key event missing:\n{log}"
    );
    assert!(log.contains("project=two"), "log:\n{log}");
    assert!(log.contains("key=acme/widget"), "log:\n{log}");
    assert!(log.contains("fallback=two"), "log:\n{log}");

    // The re-keyed project is not resolved twice: two phase-1 events only.
    assert_eq!(
        log.matches("project_key_resolved").count(),
        2,
        "the refused project must not re-emit project_key_resolved:\n{log}"
    );
    // The debug verdict event stays below INFO.
    assert!(
        !log.contains("project_key_decision"),
        "project_key_decision must not appear at INFO:\n{log}"
    );
}

/// A0-06b — the conflict fallback prefers the folder basename over the
/// display name (the opposite order from the normal resolver fallback).
#[test]
fn identity_a0_06b_conflict_fallback_prefers_the_folder() {
    let mut cfg = config(vec![
        project(
            "one",
            "C:/work/one",
            "https://github.com/acme/widget.git",
            "acme/widget",
        ),
        project(
            "display-two",
            "C:/work/folder-two",
            "https://github.com/other/widget.git",
            "acme/widget",
        ),
    ]);
    let identities = resolve_config_identities(&mut cfg);

    assert_eq!(identities[1].key, "folder-two");
    assert_ne!(identities[1].key, identities[1].name);
    assert_eq!(identities[1].source, ProjectKeySource::Folder);
    assert!(!identities[1].semantic);
    assert_eq!(identities[1].remote, "github.com/other/widget");
}

/// A0-07 — the normal resolver fallback is display name first.
#[test]
fn identity_a0_07_folder_fallback_prefers_the_display_name() {
    let mut cfg = config(vec![project("legacy", "", "", "")]);
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities[0].key, "legacy");
    assert_eq!(identities[0].source, ProjectKeySource::Folder);
    assert!(!identities[0].semantic);
    assert_eq!(identities[0].remote, "");
    assert!(
        log.contains("no key/url/remote configured"),
        "resolver warning missing:\n{log}"
    );
}

/// A0-08 — an empty display name falls back to the folder basename.
#[test]
fn identity_a0_08_empty_name_falls_back_to_the_folder_basename() {
    let mut cfg = config(vec![project("", "C:/work/folder", "", "")]);
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities[0].key, "folder");
    assert_eq!(identities[0].source, ProjectKeySource::Folder);
    assert!(!identities[0].semantic);
    assert_eq!(identities[0].remote, "");
    assert!(
        log.contains("no key/url/remote configured"),
        "resolver warning missing:\n{log}"
    );
}

/// A0-09 — empty display name and empty folder produce the empty key.
#[test]
fn identity_a0_09_empty_name_and_folder_produce_an_empty_key() {
    let mut cfg = config(vec![project("", "", "", "")]);
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities[0].key, "");
    assert_eq!(identities[0].source, ProjectKeySource::Folder);
    assert!(!identities[0].semantic);
    assert_eq!(identities[0].remote, "");
    assert!(
        log.contains("no key/url/remote configured"),
        "resolver warning missing:\n{log}"
    );
}

/// A0-10 — a non-normalizable configured URL masks a valid `origin` remote.
///
/// The resolver stops at the first non-empty source; it does not continue to
/// `origin`. The fallback is the display name, and the `remote` field stays
/// empty because the collector never reads `origin` when a URL is configured.
#[test]
fn identity_a0_10_bad_url_masks_a_valid_origin() {
    let repo = TempRepo::with_origin("git@github.com:acme/widget.git");
    let mut cfg = config(vec![project("Widget", &repo.path_str(), "not-a-url", "")]);
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities[0].key, "Widget");
    assert_eq!(identities[0].source, ProjectKeySource::Folder);
    assert!(!identities[0].semantic);
    assert_eq!(identities[0].remote, "");
    assert!(
        log.contains(r#"url "not-a-url" is not a normalizable git remote"#),
        "resolver warning missing:\n{log}"
    );
}

/// A0-11 — a non-normalizable `origin` remote (with no configured URL) falls
/// back to the folder/name key and exposes the raw remote unnormalized.
#[test]
fn identity_a0_11_bad_origin_falls_back_and_exposes_the_raw_remote() {
    let repo = TempRepo::with_origin(r"C:\local\path");
    let mut cfg = config(vec![project("Widget", &repo.path_str(), "", "")]);
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities[0].key, "Widget");
    assert_eq!(identities[0].source, ProjectKeySource::Folder);
    assert!(!identities[0].semantic);
    // Quirk (A0 §6.4): the raw remote, not a normalized one.
    assert_eq!(identities[0].remote, r"C:\local\path");
    assert!(
        log.contains(r#"remote "C:\\local\\path" is not a normalizable git remote"#),
        "resolver warning missing:\n{log}"
    );
}

/// A0-12 / A0-13 — an explicit key wins over the URL and over `origin`; the
/// `remote` field is the normalized URL, or the normalized origin when the URL
/// is empty.
#[test]
fn identity_a0_12_a0_13_explicit_key_wins_over_url_and_origin() {
    // A0-12: explicit key + configured URL.
    let mut cfg = config(vec![project(
        "Widget",
        "C:/work/Widget",
        "https://github.com/Acme/Widget.git",
        "acme/widget",
    )]);
    let identities = resolve_config_identities(&mut cfg);
    assert_eq!(identities[0].key, "acme/widget");
    assert_eq!(identities[0].source, ProjectKeySource::Explicit);
    assert!(identities[0].semantic);
    assert_eq!(identities[0].remote, "github.com/Acme/Widget");

    // A0-13: explicit key, no URL, a real origin remote.
    let repo = TempRepo::with_origin("git@github.com:Acme/Widget.git");
    let mut cfg = config(vec![project("Widget", &repo.path_str(), "", "acme/widget")]);
    let identities = resolve_config_identities(&mut cfg);
    assert_eq!(identities[0].key, "acme/widget");
    assert_eq!(identities[0].source, ProjectKeySource::Explicit);
    assert!(identities[0].semantic);
    assert_eq!(identities[0].remote, "github.com/Acme/Widget");
}

/// A0-14 — the configured URL beats a real, different `origin` remote.
#[test]
fn identity_a0_14_configured_url_beats_the_origin() {
    let repo = TempRepo::with_origin("git@github.com:other/repo.git");
    let mut cfg = config(vec![project(
        "Widget",
        &repo.path_str(),
        "https://github.com/Acme/Widget.git",
        "",
    )]);
    let identities = resolve_config_identities(&mut cfg);

    assert_eq!(identities[0].key, "github.com/Acme/Widget");
    assert_eq!(identities[0].source, ProjectKeySource::Url);
    assert!(identities[0].semantic);
    assert_eq!(identities[0].remote, "github.com/Acme/Widget");
}

/// The positive `origin` path: with no explicit key and no URL, a valid origin
/// remote is the key and the identity is semantic. (Not a numbered A0 row, but
/// required by the "true for explicit/URL/remote" semantic-flag contract.)
#[test]
fn identity_origin_remote_is_a_semantic_key() {
    let repo = TempRepo::with_origin("git@github.com:acme/widget.git");
    let mut cfg = config(vec![project("Widget", &repo.path_str(), "", "")]);
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities[0].key, "github.com/acme/widget");
    assert_eq!(identities[0].source, ProjectKeySource::Remote);
    assert!(identities[0].semantic);
    assert_eq!(identities[0].remote, "github.com/acme/widget");
    assert!(log.contains(r#"source="remote""#), "log:\n{log}");
    assert!(log.contains("semantic=true"), "log:\n{log}");
    assert!(
        !log.contains("is not a normalizable"),
        "a valid origin must not warn:\n{log}"
    );
}

/// A0-15 — a duplicate display name is a warning only; every key is unchanged.
#[test]
fn identity_a0_15_duplicate_name_is_a_warning_only() {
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
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities[0].key, "github.com/acme/widget");
    assert_eq!(identities[1].key, "github.com/other/widget");
    assert_eq!(cfg.projects[0].key, "github.com/acme/widget");
    assert_eq!(cfg.projects[1].key, "github.com/other/widget");
    assert!(
        log.contains(
            "two projects are named `Widget` but resolve to different keys \
             (`github.com/acme/widget`, `github.com/other/widget`); the second one needs an \
             explicit key"
        ),
        "DuplicateName warning missing:\n{log}"
    );
    assert!(
        !log.contains("project_key_conflict_refused"),
        "a duplicate name must not re-key anything:\n{log}"
    );
}

/// A0-16 — the same remote resolving to two keys is a warning only.
#[test]
fn identity_a0_16_same_remote_different_key_is_a_warning_only() {
    let mut cfg = config(vec![
        project(
            "one",
            "C:/work/one",
            "https://github.com/acme/widget.git",
            "",
        ),
        // Explicit key over the same remote: same remote, different key.
        project(
            "two",
            "C:/work/two",
            "https://github.com/acme/widget.git",
            "custom-key",
        ),
    ]);
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities[0].key, "github.com/acme/widget");
    assert_eq!(identities[1].key, "custom-key");
    assert_eq!(cfg.projects[0].key, "github.com/acme/widget");
    assert_eq!(cfg.projects[1].key, "custom-key");
    assert!(
        log.contains(
            "remote `github.com/acme/widget` resolves to two keys (`github.com/acme/widget`, \
             `custom-key`); the clones will not share memory until one key is aligned"
        ),
        "SameRemoteDifferentKey warning missing:\n{log}"
    );
    assert!(
        !log.contains("project_key_conflict_refused"),
        "a remote split must not re-key anything:\n{log}"
    );
}

/// A0-17 — whitespace-only key/URL/remote are treated as empty and fall back
/// to the display name (the whitespace origin is trimmed by the collector).
#[test]
fn identity_a0_17_whitespace_inputs_fall_back_to_the_folder() {
    let repo = TempRepo::with_origin("   ");
    let mut cfg = config(vec![project("Widget", &repo.path_str(), "  ", "  ")]);
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities[0].key, "Widget");
    assert_eq!(identities[0].source, ProjectKeySource::Folder);
    assert!(!identities[0].semantic);
    assert_eq!(identities[0].remote, "");
    assert!(
        log.contains("no key/url/remote configured"),
        "resolver warning missing:\n{log}"
    );
}

/// A0-18 — the hard-conflict fallback uses the display name when the folder is
/// empty.
#[test]
fn identity_a0_18_hard_conflict_with_an_empty_folder_uses_the_name() {
    let mut cfg = config(vec![
        project(
            "one",
            "C:/work/one",
            "https://github.com/acme/widget.git",
            "acme/widget",
        ),
        project(
            "two",
            "",
            "https://github.com/other/widget.git",
            "acme/widget",
        ),
    ]);
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities[0].key, "acme/widget");
    assert_eq!(identities[1].key, "two");
    assert_eq!(identities[1].source, ProjectKeySource::Folder);
    assert!(!identities[1].semantic);
    assert_eq!(identities[1].remote, "github.com/other/widget");
    assert!(
        log.contains("project_key_conflict_refused"),
        "refused-key event missing:\n{log}"
    );
    assert!(log.contains("project=two"), "log:\n{log}");
    assert!(log.contains("fallback=two"), "log:\n{log}");
}

/// A0-19 — the hard-conflict fallback is the literal `project` when the folder
/// and the display name are both empty.
#[test]
fn identity_a0_19_hard_conflict_with_no_folder_or_name_uses_project() {
    let mut cfg = config(vec![
        project(
            "one",
            "C:/work/one",
            "https://github.com/acme/widget.git",
            "acme/widget",
        ),
        project("", "", "https://github.com/other/widget.git", "acme/widget"),
    ]);
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities[0].key, "acme/widget");
    assert_eq!(identities[1].key, "project");
    assert_eq!(identities[1].source, ProjectKeySource::Folder);
    assert!(!identities[1].semantic);
    assert_eq!(identities[1].remote, "github.com/other/widget");
    assert!(
        log.contains("project_key_conflict_refused"),
        "refused-key event missing:\n{log}"
    );
    assert!(log.contains("fallback=project"), "log:\n{log}");
}

/// The A0 §5 log contract for the normal path: target `project_key`, event
/// `project_key_resolved`, fields `project`, `key`, `source`, `semantic`.
#[test]
fn identity_log_contract_project_key_resolved_fields() {
    let mut cfg = config(vec![project(
        "Widget",
        "C:/work/one",
        "https://github.com/acme/widget.git",
        "",
    )]);
    let (identities, log) = captured(|| resolve_config_identities(&mut cfg));

    assert_eq!(identities.len(), 1);
    assert!(log.contains("project_key:"), "target missing:\n{log}");
    assert!(log.contains("project_key_resolved"), "log:\n{log}");
    assert!(log.contains("project=Widget"), "log:\n{log}");
    assert!(log.contains("key=github.com/acme/widget"), "log:\n{log}");
    assert!(log.contains(r#"source="url""#), "log:\n{log}");
    assert!(log.contains("semantic=true"), "log:\n{log}");
    // The recorder's debug event is below INFO and must stay out of the
    // INFO-level contract.
    assert!(
        !log.contains("project_key_decision"),
        "project_key_decision must not appear at INFO:\n{log}"
    );
}

/// A0-20 — KNOWN PRE-EXISTING BUG, preserved by wave A and owned by wave B.
///
/// Three projects share one display name, one explicit key and three different
/// remotes. Every `SameKeyDifferentRemote` conflict re-finds the later project
/// with `.rev().find(|project| project.name == second)`, so all three conflicts
/// re-key the **last** project; the middle project keeps the shared key. Two
/// different remotes therefore still share one key.
///
/// A0-20, fixed in WQ-13 B1: the hard-conflict fallback uses the conflict's
/// own later-entry index, so repeated display names cannot re-key the wrong
/// project. The first entry keeps the shared explicit key; every later entry
/// that actually conflicts falls back to its folder.
#[test]
fn identity_a0_20_conflict_uses_its_own_entry_index() {
    let mut cfg = config(vec![
        project(
            "Widget",
            "C:/work/one",
            "https://github.com/acme/one.git",
            "shared",
        ),
        project(
            "Widget",
            "C:/work/two",
            "https://github.com/acme/two.git",
            "shared",
        ),
        project(
            "Widget",
            "C:/work/three",
            "https://github.com/acme/three.git",
            "shared",
        ),
    ]);
    let identities = resolve_config_identities(&mut cfg);

    assert_eq!(identities[0].key, "shared");
    assert_eq!(identities[0].source, ProjectKeySource::Explicit);
    assert!(identities[0].semantic);

    assert_eq!(identities[1].key, "two");
    assert_eq!(identities[1].source, ProjectKeySource::Folder);
    assert!(!identities[1].semantic);
    assert_eq!(identities[1].remote, "github.com/acme/two");

    assert_eq!(identities[2].key, "three");
    assert_eq!(identities[2].source, ProjectKeySource::Folder);
    assert!(!identities[2].semantic);
    assert_eq!(identities[2].remote, "github.com/acme/three");
}

/// Identity doc §7 — rename-continuation **parity contract** (no store).
///
/// The live §7 assertions (same id, `remote_history` grows, same search ids,
/// pre-rename session, `identity_continued` + recall memory, live old remote
/// forks) run in `live_identity_continuation.rs`. This test pins the pure
/// contract the live test consumes: a linked sighting abstains with the exact
/// `memory_reflect` envelope, a live old remote forces a fork even against a
/// hostile judgement, and a sighting with no evidence stays a new sighting
/// (the B1 mint path).
///
/// The A3 skeleton is rewritten, not deleted: the wave-A note said the live
/// assertions could not be written against the mutable key resolver; the
/// assigned id + continuation domain now make the parity half honest.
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
            shared: if signals { 3 } else { 0 },
            local_total: 3,
            candidate_total: 3,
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
fn identity_rename_continuation_acceptance() {
    // 1. A linked sighting (rename-shaped evidence, no declaration) abstains
    //    and the recorder buffers the exact identity `memory_reflect` task.
    let facts = continuation_facts(continuation_candidate(OldRemoteReachability::Dead, true));
    let domain = ContinuationDomain::new(facts.clone());
    let mut recorder = ContinuationRecorder::new(facts, "parity");
    let outcome = decide(&domain, DecisionPolicy::deterministic(), &mut recorder)
        .expect("continuation decision");
    let task = outcome.task().expect("the linked sighting abstains");
    assert_eq!(task.policy, ibis_decide::OnAbstain::Task);
    assert_eq!(task.subject, "github.com/acme/ibis");
    assert!(
        task.reason.contains("recorded resolution"),
        "the task carries the rationale: {}",
        task.reason
    );
    assert!(
        task.invariants_applied
            .iter()
            .any(|invariant| invariant.id == "no_single_source_concludes_continuation"),
        "the no-single-source advisory is recorded"
    );
    assert_eq!(recorder.errors().len(), 0);
    assert_eq!(recorder.pending().len(), 1);
    let envelope = &recorder.pending()[0];
    assert_eq!(
        envelope.kind,
        ibis_optimization::tasks::TASK_KIND_MEMORY_REFLECT
    );
    assert_eq!(envelope.project, PARENT);
    assert!(envelope.params.cluster_id.is_none());
    assert_eq!(
        envelope.params.decision_subject.as_deref(),
        Some("github.com/acme/ibis")
    );
    assert_eq!(envelope.params.decision_policy.as_deref(), Some("task"));
    assert_eq!(
        envelope.active_key,
        "memory_reflect:identity:github.com/acme/ibis"
    );
    assert!(
        !envelope
            .active_key
            .starts_with("memory_reflect:memory_cluster"),
        "the identity key cannot collide with the cluster key"
    );
    let evidence: serde_json::Value =
        serde_json::from_str(envelope.params.decision_evidence.as_deref().unwrap())
            .expect("the task evidence is JSON");
    assert_eq!(evidence["candidate"], PARENT);
    assert_eq!(evidence["remote"], "github.com/acme/ibis");
    assert_eq!(evidence["tension"], "tense");
    assert!(evidence["evidence"]
        .as_array()
        .is_some_and(|evidence| !evidence.is_empty()));

    // The cluster path is byte-identical: a cluster `memory_reflect` task
    // serializes without the additive `decision_*` keys.
    let cluster = ibis_server::tasks::NewTask::memory_reflect(
        "proj",
        "memory_cluster:⟨c1⟩",
        None,
        Some(0.5),
        "parity",
    )
    .expect("cluster envelope");
    let cluster_json = serde_json::to_value(&cluster.params).expect("cluster json");
    for key in [
        "decision_subject",
        "decision_reason",
        "decision_policy",
        "decision_evidence",
    ] {
        assert!(
            cluster_json.get(key).is_none(),
            "the cluster envelope must not grow {key}: {cluster_json}"
        );
    }
    assert_ne!(cluster.active_key, envelope.active_key);

    // 2. A live old remote forces a fork, even when the judgement says
    //    `continued`. The law is evaluated before the tension gate.
    let facts = continuation_facts(continuation_candidate(OldRemoteReachability::Live, false));
    let hostile = HostileContinuationDomain(ContinuationDomain::new(facts));
    let mut memory = MemoryRecorder::<ContinuationConclusion>::new();
    let outcome =
        decide(&hostile, DecisionPolicy::deterministic(), &mut memory).expect("forced fork");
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
    assert!(memory.tasks().is_empty());

    // 3. No evidence is a new sighting, not an abstention: the B1 mint path
    //    for a different repo with the same label is preserved.
    let facts = continuation_facts(continuation_candidate(
        OldRemoteReachability::Unknown,
        false,
    ));
    let domain = ContinuationDomain::new(facts.clone());
    let mut recorder = ContinuationRecorder::new(facts, "parity");
    let outcome =
        decide(&domain, DecisionPolicy::deterministic(), &mut recorder).expect("new sighting");
    assert_eq!(
        outcome.verdict().map(|verdict| &verdict.conclusion),
        Some(&ContinuationConclusion::NewSighting)
    );
    assert!(recorder.pending().is_empty());
}

/// WQ-13 C5 — the auto judge contract (no store).
///
/// A labelled fake `ContinuationJudge` (the `JudgeProvider` view) decides
/// `continued` on a dead old remote; the engine rejects an empty rationale;
/// an unavailable provider falls back to the task; and the live-old-remote law
/// is evaluated before the provider, so a hostile `continued` is a forced
/// fork. The live resolver path is `live_identity_continuation.rs`.
#[test]
fn identity_auto_judge_contract_and_hard_law() {
    let facts = continuation_facts(continuation_candidate(OldRemoteReachability::Dead, true));
    let judge = ContinuationJudge::decided_with(
        Judgement {
            conclusion: ContinuationConclusion::Continued {
                candidate: PARENT.to_string(),
            },
            confidence: Confidence::Probable,
            rationale: "fake-judge: the ancestry, tree and layout continue the repo; the old \
                        remote is dead"
                .to_string(),
            reversible_by: ReversibleBy::action(
                "ibis identity undo --decision <task> --reason <text>",
            ),
        },
        ContinuationJudgeRecord {
            provider: "fake-judge".to_string(),
            model: Some("fake-model".to_string()),
            prompt_tokens: 11,
            completion_tokens: 7,
            usd_per_mtok_in: None,
            usd_per_mtok_out: None,
            cost_usd: 0.0,
        },
    );
    let mut recorder = MemoryRecorder::<ContinuationConclusion>::new();
    let outcome = decide_with_provider(
        &ContinuationDomain::new(facts.clone()),
        DecisionPolicy::reason(),
        &judge,
        &mut recorder,
    )
    .expect("the auto judge decides");
    let verdict = outcome.verdict().expect("a provider verdict");
    assert_eq!(
        verdict.conclusion,
        ContinuationConclusion::Continued {
            candidate: PARENT.to_string()
        }
    );
    assert_eq!(verdict.confidence, Confidence::Probable);
    assert!(
        verdict.rationale.contains("fake-judge"),
        "{}",
        verdict.rationale
    );
    assert_eq!(
        judge.record().map(|record| record.provider.as_str()),
        Some("fake-judge")
    );

    // An empty rationale is rejected: no verdict is fabricated.
    let empty = ContinuationJudge::decided(Judgement {
        conclusion: ContinuationConclusion::Continued {
            candidate: PARENT.to_string(),
        },
        confidence: Confidence::Certain,
        rationale: "   ".to_string(),
        reversible_by: ReversibleBy::None,
    });
    let error = decide_with_provider(
        &ContinuationDomain::new(facts.clone()),
        DecisionPolicy::reason(),
        &empty,
        &mut recorder,
    )
    .expect_err("an empty rationale is rejected");
    assert!(
        matches!(error, ibis_decide::DecisionError::EmptyRationale { .. }),
        "{error:?}"
    );

    // A missing provider falls back to the task path (the B5 abstention).
    let unavailable = ContinuationJudge::unavailable("no AI provider is configured");
    let outcome = decide_with_provider(
        &ContinuationDomain::new(facts.clone()),
        DecisionPolicy::reason(),
        &unavailable,
        &mut recorder,
    )
    .expect("an unavailable provider tasks");
    let task = outcome.task().expect("the task path");
    assert!(
        task.reason.contains("provider unavailable"),
        "{}",
        task.reason
    );

    // The hard law is evaluated before the provider: a hostile `continued`
    // with a live old remote is a forced fork.
    let facts = continuation_facts(continuation_candidate(OldRemoteReachability::Live, false));
    let hostile = HostileContinuationDomain(ContinuationDomain::new(facts));
    let mut memory = MemoryRecorder::<ContinuationConclusion>::new();
    let outcome = decide_with_provider(&hostile, DecisionPolicy::reason(), &judge, &mut memory)
        .expect("the law forces a fork");
    let verdict = outcome.verdict().expect("a forced verdict, not a task");
    assert_eq!(
        verdict.conclusion,
        ContinuationConclusion::Forked {
            candidate: PARENT.to_string()
        }
    );
    assert!(verdict
        .invariants_applied
        .iter()
        .any(|invariant| invariant.id == "live_old_remote_is_a_fork" && invariant.forced));
    assert!(memory.tasks().is_empty());
}
