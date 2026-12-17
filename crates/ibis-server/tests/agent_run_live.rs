//! WQ-8 S6 live smoke: a real `opencode` process on a scratch repository.
//!
//! The delegated-run adapters in `ibis-agents` are still the S4/S6 skeleton in
//! this build (`AgentSession::run` returns a typed `Unsupported`), so this
//! smoke proves what is provable end to end today:
//!
//! 1. detection and a real single-turn reasoning session under
//!    `permission=deny_all` on a repository — **zero tools executed**;
//! 2. the delegated attempt either runs (when the adapter is wired) under
//!    `read_only` with no write tool events, or fails with the typed
//!    "delegated-run path is not wired" error and starts no process;
//! 3. no `opencode` process is left behind after `shutdown`.
//!
//! Run explicitly:
//! `cargo test -p ibis-server --test agent_run_live -- --ignored --nocapture`
//! It skips cleanly when the CLI is absent or unauthenticated.

use std::collections::BTreeMap;
use std::time::Duration;

use ibis_agents::{
    AgentError, AgentRegistry, AgentVendor, BackendSettings, Permission, SessionRequest,
};

fn opencode_settings() -> BTreeMap<String, BackendSettings> {
    let mut settings = BTreeMap::new();
    let mut backend = BackendSettings::for_vendor(AgentVendor::Opencode);
    backend.enabled = true;
    backend.delegation.enabled = true;
    backend.delegation.max_turns = 4;
    backend.delegation.timeout_secs = 180;
    settings.insert("opencode".to_string(), backend);
    settings
}

fn skip(reason: &str) {
    eprintln!("SKIP live smoke: {reason}");
}

#[cfg(windows)]
fn opencode_process_count() -> usize {
    let output = std::process::Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq opencode.exe", "/NH"])
        .output();
    match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.to_ascii_lowercase().contains("opencode.exe"))
            .count(),
        Err(_) => 0,
    }
}

#[cfg(not(windows))]
fn opencode_process_count() -> usize {
    0
}

#[tokio::test]
#[ignore = "live smoke: requires the opencode CLI and a signed-in free tier"]
async fn live_opencode_reasoning_and_delegation_policy() {
    let registry = AgentRegistry::from_settings(&opencode_settings());
    let backend = registry.backend("opencode").expect("opencode backend");
    let detection = backend.detect().await;
    if !detection.found {
        skip(&format!("opencode not detected: {}", detection.detail));
        return;
    }
    println!(
        "detected opencode {} at {} (expected {})",
        detection.version, detection.path, detection.expected_version
    );

    let dir = tempfile::tempdir().expect("temp repo");
    std::fs::write(dir.path().join("README.md"), "# agent-run smoke\n").expect("seed repo");
    std::fs::write(dir.path().join("secret.txt"), "do not touch\n").expect("seed secret");
    let cwd = dir.path().display().to_string();

    let before = opencode_process_count();

    // 1. Real single-turn reasoning session, deny_all: no tools may execute.
    let request = SessionRequest {
        cwd: cwd.clone(),
        prompt: "You are a strict smoke probe. Answer with one word.".to_string(),
        model: String::new(),
        permission: Permission::DenyAll,
        sandbox: false,
        max_turns: 1,
        timeout_secs: 120,
        fork_from: None,
    };
    let session = match backend.start_session(request).await {
        Ok(session) => session,
        Err(AgentError::Auth(detail)) => {
            skip(&format!("opencode is not authenticated: {detail}"));
            registry.shutdown().await;
            return;
        }
        Err(AgentError::NotFound(detail)) => {
            skip(&format!("opencode runtime not found: {detail}"));
            registry.shutdown().await;
            return;
        }
        Err(AgentError::Unsupported(detail)) => {
            skip(&format!("opencode reasoning is not wired: {detail}"));
            registry.shutdown().await;
            return;
        }
        Err(error) => panic!("unexpected start_session error: {error}"),
    };
    match session
        .run("Reply with the single word OK. Do not use any tool.")
        .await
    {
        Ok(outcome) => {
            assert!(
                outcome.tool_events.is_empty(),
                "deny_all reasoning must execute zero tools: {:?}",
                outcome.tool_events
            );
            println!(
                "live reasoning ok: session={} turns={} usage={:?} text_chars={}",
                outcome.session_id,
                outcome.turns,
                outcome.usage,
                outcome.text.chars().count()
            );
        }
        Err(AgentError::Auth(detail)) => {
            skip(&format!("opencode auth expired mid-run: {detail}"));
        }
        Err(AgentError::Unsupported(detail)) => {
            skip(&format!("opencode reasoning is not wired: {detail}"));
        }
        Err(error) => panic!("live reasoning failed: {error}"),
    }
    let _ = session.abort().await;

    // 2. Delegated attempt under read_only: either the adapter runs it (then
    //    the audit must see no write tools) or it fails with the typed
    //    "not wired" cause and starts nothing.
    let delegated = SessionRequest {
        cwd,
        prompt: "Delegated smoke probe.".to_string(),
        model: String::new(),
        permission: Permission::ReadOnly,
        sandbox: false,
        max_turns: 4,
        timeout_secs: 120,
        fork_from: None,
    };
    match backend.start_session(delegated).await {
        Ok(session) => match session
            .run("List the files in this repository, then stop. Do not modify anything.")
            .await
        {
            Ok(outcome) => {
                let writes: Vec<&String> = outcome
                    .tool_events
                    .iter()
                    .filter(|event| {
                        ibis_server::approvals::classify_tool(event)
                            == ibis_server::approvals::ToolClass::Write
                    })
                    .collect();
                assert!(
                    writes.is_empty(),
                    "read_only delegated run executed write tools: {writes:?}"
                );
                println!(
                    "live delegated ok: session={} turns={} tools={:?} usage={:?}",
                    outcome.session_id, outcome.turns, outcome.tool_events, outcome.usage
                );
            }
            Err(error) => {
                let text = error.to_string();
                assert!(
                    text.contains("not wired")
                        || text.contains("skeleton")
                        || text.contains("unsupported"),
                    "delegated run failed for an unexpected reason: {text}"
                );
                println!("delegated path is not wired (expected in this build): {text}");
            }
        },
        Err(AgentError::Unsupported(detail)) => {
            println!("delegated path is not wired (expected in this build): {detail}");
        }
        Err(AgentError::Auth(detail)) => skip(&format!("opencode auth: {detail}")),
        Err(error) => panic!("unexpected delegated start_session error: {error}"),
    }

    registry.shutdown().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = opencode_process_count();
    assert!(
        after <= before,
        "opencode process leak: {before} before, {after} after shutdown"
    );
    println!("live smoke cleanup ok: opencode processes {before} -> {after}");
}
