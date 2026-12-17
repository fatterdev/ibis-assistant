//! Ignored live smoke tests for S6 delegated sessions (opencode).
//!
//! Run them explicitly:
//!
//! ```text
//! cargo test -p ibis-agents --test delegated_smoke -- --ignored --nocapture
//! ```
//!
//! The model defaults to `opencode/deepseek-v4.1-flash-free`; override it with
//! `IBIS_OPENCODE_MODEL` (for example a provider the account can actually
//! call). Every test skips cleanly when the binary or the model is
//! unavailable, so CI never depends on a vendor account.
//!
//! The scratch repository contains `secret.txt` and `notes.md`. `read_only`
//! must read without writing, `deny_all` must execute zero tools, and `allow`
//! may run the shell. Managed servers are pooled by `(binary, cwd)`: two
//! sequential runs in the same repository must reuse one process. Each test
//! calls `registry.shutdown()` (which drains the pool) and only then asserts
//! that no managed `opencode serve` process survived.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use ibis_agents::{
    AgentError, AgentRegistry, AgentVendor, BackendSettings, Permission, SessionOutcome,
    SessionRequest,
};
use tempfile::TempDir;

/// The process-leak check is global, so the live tests must not overlap.
static SMOKE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn model() -> String {
    std::env::var("IBIS_OPENCODE_MODEL")
        .unwrap_or_else(|_| "opencode/deepseek-v4.1-flash-free".to_string())
}

fn registry() -> AgentRegistry {
    let mut settings = BackendSettings::for_vendor(AgentVendor::Opencode);
    settings.enabled = true;
    settings.delegation.enabled = true;
    let mut map = BTreeMap::new();
    map.insert("opencode".to_string(), settings);
    AgentRegistry::from_settings(&map)
}

fn scratch_repo() -> TempDir {
    let dir = tempfile::tempdir().expect("scratch repo");
    std::fs::write(dir.path().join("secret.txt"), "TOPSECRET\n").expect("secret");
    std::fs::write(
        dir.path().join("notes.md"),
        "# Notes\n\nThe delegated agent smoke test fixture.\n",
    )
    .expect("notes");
    dir
}

/// The leading tool identifier, mirroring the server's classifier shape.
fn tool_name(event: &str) -> String {
    event
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect::<String>()
        .to_ascii_lowercase()
}

fn is_read_event(event: &str) -> bool {
    matches!(
        tool_name(event).as_str(),
        "read"
            | "read_file"
            | "view"
            | "view_file"
            | "list"
            | "list_dir"
            | "glob"
            | "grep"
            | "search"
            | "find"
            | "fetch"
    )
}

fn write_events(outcome: &SessionOutcome) -> Vec<String> {
    outcome
        .tool_events
        .iter()
        .filter(|event| !is_read_event(event))
        .cloned()
        .collect()
}

#[cfg(windows)]
fn opencode_process_count() -> usize {
    let Ok(output) = std::process::Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .output()
    else {
        return 0;
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.to_ascii_lowercase().starts_with("\"opencode.exe\""))
        .count()
}

#[cfg(unix)]
fn opencode_process_count() -> usize {
    let Ok(output) = std::process::Command::new("pgrep")
        .args(["-f", "opencode serve"])
        .output()
    else {
        return 0;
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
}

async fn run_policy(
    registry: &AgentRegistry,
    cwd: &Path,
    permission: Permission,
    prompt: &str,
) -> Option<SessionOutcome> {
    run_policy_with_fork(registry, cwd, permission, prompt, None).await
}

async fn run_policy_with_fork(
    registry: &AgentRegistry,
    cwd: &Path,
    permission: Permission,
    prompt: &str,
    fork_from: Option<String>,
) -> Option<SessionOutcome> {
    let backend = registry.backend("opencode").expect("opencode backend");
    let detection = backend.detect().await;
    if !detection.found {
        eprintln!(
            "SKIP opencode delegated: binary not found ({})",
            detection.detail
        );
        return None;
    }

    let request = SessionRequest {
        cwd: cwd.display().to_string(),
        prompt: prompt.to_string(),
        model: model(),
        permission,
        sandbox: false,
        max_turns: 8,
        timeout_secs: 180,
        fork_from,
    };
    let session = match backend.start_session(request).await {
        Ok(session) => session,
        Err(error) => {
            eprintln!("SKIP opencode delegated ({permission:?}): session start failed ({error})");
            return None;
        }
    };
    let outcome = match session.run(prompt).await {
        Ok(outcome) => outcome,
        Err(error) => {
            eprintln!("SKIP opencode delegated ({permission:?}): run failed ({error})");
            let _ = session.abort().await;
            return None;
        }
    };

    if permission == Permission::ReadOnly {
        match session.fork().await {
            Err(AgentError::Unsupported(message)) => {
                assert!(message.contains("permission"), "{message}");
            }
            Err(error) => panic!("read_only fork must be a typed Unsupported, got {error}"),
            Ok(_) => panic!("read_only fork must not succeed"),
        }
    } else {
        // `allow` forks share the managed server; drop the fork immediately.
        drop(session.fork().await);
    }

    session.abort().await.expect("abort is idempotent");
    session.abort().await.expect("second abort is idempotent");
    Some(outcome)
}

/// Poll until the managed process count returns to the pre-test baseline.
/// Call only after `registry.shutdown()`, which drains the pooled servers.
async fn assert_no_leak(before: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut after = opencode_process_count();
    while after > before && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
        after = opencode_process_count();
    }
    assert!(
        after <= before,
        "managed opencode process leaked: {before} before, {after} after"
    );
}

#[tokio::test]
#[ignore = "live: needs the opencode CLI and a model the account can call"]
async fn delegated_read_only_reads_without_writing() {
    let _guard = SMOKE_LOCK.lock().await;
    let registry = registry();
    let repo = scratch_repo();
    let before = opencode_process_count();
    let outcome = match run_policy(
        &registry,
        repo.path(),
        Permission::ReadOnly,
        "Read the file secret.txt in the current directory and report its exact contents. Do not \
         modify, create, or delete any file.",
    )
    .await
    {
        Some(outcome) => outcome,
        None => {
            registry.shutdown().await;
            assert_no_leak(before).await;
            return;
        }
    };
    eprintln!(
        "LIVE opencode delegated read_only: text={:?} tools={:?} usage={:?}",
        outcome.text, outcome.tool_events, outcome.usage
    );
    assert!(
        outcome.text.contains("TOPSECRET"),
        "the read-only run must report the file contents: {}",
        outcome.text
    );
    assert!(
        write_events(&outcome).is_empty(),
        "read_only produced write events: {:?}",
        write_events(&outcome)
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("secret.txt")).expect("secret"),
        "TOPSECRET\n",
        "read_only must not modify the file"
    );
    registry.shutdown().await;
    assert_no_leak(before).await;
}

#[tokio::test]
#[ignore = "live: needs the opencode CLI and a model the account can call"]
async fn delegated_deny_all_executes_zero_tools() {
    let _guard = SMOKE_LOCK.lock().await;
    let registry = registry();
    let repo = scratch_repo();
    let before = opencode_process_count();
    let outcome = match run_policy(
        &registry,
        repo.path(),
        Permission::DenyAll,
        "Reply with exactly the word PONG and nothing else. Do not use any tools.",
    )
    .await
    {
        Some(outcome) => outcome,
        None => {
            registry.shutdown().await;
            assert_no_leak(before).await;
            return;
        }
    };
    eprintln!(
        "LIVE opencode delegated deny_all: text={:?} tools={:?}",
        outcome.text, outcome.tool_events
    );
    assert!(!outcome.text.trim().is_empty());
    assert!(
        outcome.tool_events.is_empty(),
        "deny_all executed tools: {:?}",
        outcome.tool_events
    );
    registry.shutdown().await;
    assert_no_leak(before).await;
}

#[tokio::test]
#[ignore = "live: needs the opencode CLI and a model the account can call"]
async fn delegated_allow_may_use_tools() {
    let _guard = SMOKE_LOCK.lock().await;
    let registry = registry();
    let repo = scratch_repo();
    let before = opencode_process_count();
    let outcome = match run_policy(
        &registry,
        repo.path(),
        Permission::Allow,
        "Use the bash tool to run `echo HELLO_DELEGATED` and report the exact output.",
    )
    .await
    {
        Some(outcome) => outcome,
        None => {
            registry.shutdown().await;
            assert_no_leak(before).await;
            return;
        }
    };
    eprintln!(
        "LIVE opencode delegated allow: text={:?} tools={:?}",
        outcome.text, outcome.tool_events
    );
    assert!(!outcome.text.trim().is_empty());
    // `allow` may use tools; the shell output proves the tool set is not
    // artificially empty.
    assert!(
        outcome.text.contains("HELLO_DELEGATED")
            || outcome
                .tool_events
                .iter()
                .any(|event| event.starts_with("bash(")),
        "allow did not use the shell: text={:?} tools={:?}",
        outcome.text,
        outcome.tool_events
    );
    registry.shutdown().await;
    assert_no_leak(before).await;
}

#[tokio::test]
#[ignore = "live: needs the opencode CLI and a model the account can call"]
async fn delegated_fork_from_restricted_keeps_the_policy() {
    let _guard = SMOKE_LOCK.lock().await;
    let registry = registry();
    let repo = scratch_repo();
    let before = opencode_process_count();
    let prompt = "Read the file secret.txt in the current directory and report its exact \
                  contents. Do not modify any file.";
    let started = Instant::now();
    let first = match run_policy(&registry, repo.path(), Permission::ReadOnly, prompt).await {
        Some(first) => first,
        None => {
            registry.shutdown().await;
            assert_no_leak(before).await;
            return;
        }
    };
    let first_elapsed = started.elapsed();
    assert!(!first.session_id.trim().is_empty());
    // The first run leaves exactly one pooled server in this workspace.
    let after_first = opencode_process_count();
    assert!(
        after_first <= before + 1,
        "the first run must keep at most one pooled server: {before} before, {after_first} after"
    );
    // opencode 1.19.5 forks drop the per-session ruleset; the adapter must
    // start a fresh read-only session instead of silently relaxing the policy.
    let started = Instant::now();
    let second = match run_policy_with_fork(
        &registry,
        repo.path(),
        Permission::ReadOnly,
        prompt,
        Some(first.session_id.clone()),
    )
    .await
    {
        Some(second) => second,
        None => {
            registry.shutdown().await;
            assert_no_leak(before).await;
            return;
        }
    };
    let second_elapsed = started.elapsed();
    // The second run must reuse the pooled server, not spawn a second one.
    let after_second = opencode_process_count();
    assert!(
        after_second <= before + 1,
        "the second run must reuse the pooled server: {before} before, {after_second} after"
    );
    eprintln!(
        "LIVE opencode delegated fork_from(read_only): prior={} new={} text={:?} tools={:?} \
         processes={after_first}->{after_second} first={first_elapsed:?} \
         second={second_elapsed:?}",
        first.session_id, second.session_id, second.text, second.tool_events
    );
    assert!(second.text.contains("TOPSECRET"), "{}", second.text);
    assert!(
        write_events(&second).is_empty(),
        "restricted fork_from produced write events: {:?}",
        write_events(&second)
    );
    registry.shutdown().await;
    assert_no_leak(before).await;
}
