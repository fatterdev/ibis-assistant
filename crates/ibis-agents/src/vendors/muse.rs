//! Meta Muse Code adapter (`muse-codes`).
//!
//! # Delegated constraints (S6)
//!
//! - `deny_all` is a typed `Unsupported`: Muse cannot disable its read tools,
//!   so zero tool events cannot be guaranteed.
//! - `read_only` / `ask`: `--disable-write --disable-shell --disable-web-tools`
//!   with `--max-model-steps`; the CLI's own sandbox stays enabled.
//! - `allow`: the full tool set, approvals and user questions disabled (a
//!   headless run cannot answer them), sandbox still enabled.
//! - `fork_from` reuses the session id (`--session-id` continues that session);
//!   `fork()` is `Unsupported` because the CLI has no fork.
//! - `SessionRequest.sandbox` is informational; Muse's own sandbox is never
//!   disabled by this adapter.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use muse_codes::auth::{
    credentials_path, credentials_present, AuthFile, DeviceLoginFlow, META_API_KEY_VAR,
};
use muse_codes::{ExecRun, MuseExecBuilder, MuseModel, MusePayload, Provider};

use crate::login::{LoginShared, LoginSlot};
use crate::process;
use crate::session;
use crate::{
    AgentBackend, AgentError, AgentSession, AgentVendor, AuthStatus, BackendSettings, Detection,
    HealthReport, LoginFlow, ModelInfo, Permission, SessionOutcome, SessionRequest, UsageInfo,
};

pub(crate) struct MuseBackend {
    settings: BackendSettings,
    login: LoginSlot,
}

impl MuseBackend {
    pub(crate) fn new(settings: BackendSettings) -> Self {
        Self {
            settings,
            login: LoginSlot::new(),
        }
    }
}

#[async_trait]
impl AgentBackend for MuseBackend {
    fn vendor(&self) -> AgentVendor {
        AgentVendor::Muse
    }

    fn settings(&self) -> &BackendSettings {
        &self.settings
    }

    async fn detect(&self) -> Detection {
        process::detect_vendor(AgentVendor::Muse, &self.settings.binary).await
    }

    async fn auth_status(&self) -> AuthStatus {
        let present = credentials_present();
        let path = credentials_path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "~/.config/muse/auth.json".to_string());
        let detail = if std::env::var(META_API_KEY_VAR).is_ok_and(|value| !value.trim().is_empty())
        {
            format!("credential present via {META_API_KEY_VAR}")
        } else {
            match std::fs::read_to_string(&path) {
                Ok(raw) => match serde_json::from_str::<AuthFile>(&raw) {
                    Ok(file) if !file.providers.is_empty() => format!(
                        "saved providers in {path}: {}",
                        file.providers
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    Ok(_) => format!("no provider in {path}"),
                    Err(error) => {
                        format!("{path} is unparseable ({error}); assuming authenticated")
                    }
                },
                Err(_) => format!("no credential (META_API_KEY unset and no file at {path})"),
            }
        };
        AuthStatus {
            exposed: true,
            authenticated: present,
            identity: String::new(),
            plan: String::new(),
            detail,
        }
    }

    async fn login_start(&self) -> Result<LoginFlow, AgentError> {
        let path = process::find_binary(&self.settings.binary)?;
        let binary = path.to_string_lossy().into_owned();
        self.login.start(true, move |shared| async move {
            drive_login(binary, shared).await
        })
    }

    async fn login_status(&self, flow_id: &str) -> Result<LoginFlow, AgentError> {
        self.login.status(flow_id)
    }

    async fn login_complete(&self, flow_id: &str, code: &str) -> Result<LoginFlow, AgentError> {
        self.login.complete(flow_id, code).await
    }

    async fn login_cancel(&self, flow_id: &str) -> Result<(), AgentError> {
        self.login.cancel(flow_id).await
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, AgentError> {
        Ok(MuseModel::known()
            .iter()
            .map(|model| ModelInfo {
                id: model.cli_arg().to_string(),
                label: model.display_name().to_string(),
            })
            .collect())
    }

    /// Muse reports per-run usage in its journal; there is no account-wide
    /// usage endpoint in the SDK, so no numbers are invented here.
    async fn usage(&self) -> Result<Option<UsageInfo>, AgentError> {
        Ok(None)
    }

    async fn health(&self) -> HealthReport {
        let detection = self.detect().await;
        let auth = self.auth_status().await;
        super::health_from(detection, auth)
    }

    async fn start_session(
        &self,
        req: SessionRequest,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        session::start_session(self, req).await
    }

    async fn shutdown(&self) {
        self.login.shutdown().await;
    }
}

/// Delegated (S6) policy. Muse has no approval gate and no way to disable its
/// read tools, so `deny_all` is not representable; `read_only` disables
/// write/shell/web and `allow` keeps the full tool set. The shell sandbox
/// stays enabled in both cases (Muse's default `proxy-only` network policy).
#[derive(Debug, Clone, PartialEq, Eq)]
struct MuseDelegatedPolicy {
    /// Effective policy (an `ask` turn-level approval runs as `read_only`).
    permission: Permission,
    read_only: bool,
}

impl MuseDelegatedPolicy {
    fn for_permission(permission: Permission) -> Result<Self, AgentError> {
        match permission {
            Permission::DenyAll => Err(AgentError::Unsupported(
                "muse cannot disable its read tools, so `deny_all` cannot guarantee zero tool \
                 events; use read_only or another backend"
                    .to_string(),
            )),
            Permission::ReadOnly | Permission::Ask => Ok(Self {
                permission: Permission::ReadOnly,
                read_only: true,
            }),
            Permission::Allow => Ok(Self {
                permission,
                read_only: false,
            }),
        }
    }
}

/// Build the S6 delegated session: one `muse exec --json` agent loop under the
/// policy's tool restrictions. `session_id` doubles as the resume id.
pub(crate) async fn start_delegated_session(
    backend: &dyn AgentBackend,
    req: SessionRequest,
) -> Result<Box<dyn AgentSession>, AgentError> {
    let policy = MuseDelegatedPolicy::for_permission(req.permission)?;
    let settings = backend.settings();
    let binary = process::resolve_binary(AgentVendor::Muse, &settings.binary)?;
    let session_id = req
        .fork_from
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "ibis-agents-{}-{}",
                std::process::id(),
                NEXT_DELEGATED_SESSION.fetch_add(1, Ordering::Relaxed)
            )
        });

    let mut builder = MuseExecBuilder::new(req.prompt.clone())
        .binary(binary.to_string_lossy().into_owned())
        .provider(Provider::Meta)
        .session_id(session_id.clone())
        // A headless run cannot answer approvals or questions; the policy is
        // enforced by the tool restrictions and the server's post-turn audit.
        .disable_approval(true)
        .disable_request_user_input(true)
        .max_model_steps(u64::from(req.max_turns.max(2)));
    if !req.cwd.trim().is_empty() {
        builder = builder.working_directory(req.cwd.trim());
    }
    if !req.model.trim().is_empty() {
        builder = builder.model(req.model.trim());
    }
    if policy.read_only {
        builder = builder
            .disable_write(true)
            .disable_shell(true)
            .disable_web_tools(true);
    }

    let run = ExecRun::spawn(&builder).await.map_err(map_muse_error)?;
    tracing::debug!(
        session = %session_id,
        policy = policy.permission.as_str(),
        "started muse delegated session"
    );

    Ok(Box::new(MuseDelegatedSession {
        id: session_id,
        run: tokio::sync::Mutex::new(Some(run)),
        timeout: Duration::from_secs(req.timeout_secs.max(1)),
        aborted: AtomicBool::new(false),
    }))
}

static NEXT_DELEGATED_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct MuseDelegatedSession {
    id: String,
    run: tokio::sync::Mutex<Option<ExecRun>>,
    timeout: Duration,
    aborted: AtomicBool,
}

#[async_trait]
impl AgentSession for MuseDelegatedSession {
    fn id(&self) -> &str {
        &self.id
    }

    async fn run(&self, _prompt: &str) -> Result<SessionOutcome, AgentError> {
        // Muse takes the prompt at process spawn; the delegated pass passes the
        // same prompt to `start_session` and `run`.
        if self.aborted.load(Ordering::SeqCst) {
            return Err(AgentError::Denied(
                "muse delegated session was aborted".to_string(),
            ));
        }

        let mut guard = self.run.lock().await;
        let run = guard
            .as_mut()
            .ok_or_else(|| AgentError::Denied("muse delegated session was aborted".to_string()))?;

        let deadline = Instant::now() + self.timeout;
        let mut text = String::new();
        let mut tool_events = Vec::new();
        let mut usage = None;
        let mut turns = 1u32;

        let result = loop {
            if self.aborted.load(Ordering::SeqCst) {
                break Err(AgentError::Denied(
                    "muse delegated session was aborted".to_string(),
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break Err(AgentError::Timeout(format!(
                    "muse run did not finish within {:?}",
                    self.timeout
                )));
            }
            match tokio::time::timeout(remaining.min(Duration::from_secs(1)), run.next_record())
                .await
            {
                Err(_) => continue,
                Ok(Ok(Some(record))) => match record.typed_payload() {
                    Ok(MusePayload::RunOutputDelta(delta)) => text.push_str(&delta.text),
                    Ok(MusePayload::ToolResult(tool)) => {
                        tool_events.push(format_tool_result(&tool));
                    }
                    Ok(MusePayload::RunUsage(reported)) => {
                        turns = u32::try_from(reported.calls).unwrap_or(1).max(1);
                        usage = Some(muse_usage(&reported));
                    }
                    Ok(MusePayload::RunTerminal(terminal)) => {
                        if let Some(final_text) = terminal.text {
                            text = final_text;
                        }
                        break Ok(());
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::debug!(%error, "muse payload type not modelled; ignored");
                    }
                },
                Ok(Ok(None)) => break Ok(()),
                Ok(Err(error)) => break Err(map_muse_error(error)),
            }
        };

        if result.is_err() {
            if let Some(mut run) = guard.take() {
                let _ = run.kill().await;
            }
        }
        result?;

        Ok(SessionOutcome {
            session_id: self.id.clone(),
            text,
            turns,
            usage,
            tool_events,
        })
    }

    async fn abort(&self) -> Result<(), AgentError> {
        self.aborted.store(true, Ordering::SeqCst);
        let mut guard = self.run.lock().await;
        if let Some(mut run) = guard.take() {
            let _ = run.kill().await;
        }
        Ok(())
    }

    async fn fork(&self) -> Result<Box<dyn AgentSession>, AgentError> {
        Err(AgentError::Unsupported(format!(
            "muse session `{}`: the CLI has no fork; use `fork_from` with the session id to \
             continue it",
            self.id
        )))
    }
}

fn format_tool_result(result: &muse_codes::ToolResult) -> String {
    let name = result.tool_name().unwrap_or("tool");
    let outcome = result.outcome().unwrap_or("unknown");
    format!(
        "{name}({}) {outcome}: {}",
        result.call_id,
        process::truncate(&result.text, 120)
    )
}

fn muse_usage(reported: &muse_codes::RunUsage) -> UsageInfo {
    let input_tokens: u64 = reported
        .models
        .iter()
        .map(|model| model.input_tokens.saturating_add(model.cached_tokens))
        .sum();
    let output_tokens: u64 = reported
        .models
        .iter()
        .map(|model| model.output_tokens.saturating_add(model.reasoning_tokens))
        .sum();
    UsageInfo {
        requests: reported.calls,
        input_tokens,
        output_tokens,
        quota: reported
            .allowance
            .as_ref()
            .and_then(|allowance| allowance.window.clone())
            .unwrap_or_default(),
        detail: format!(
            "muse run usage ({} completed, {} failed, {} cancelled)",
            reported.completed_calls, reported.failed_calls, reported.cancelled_calls
        ),
        ..UsageInfo::default()
    }
}

fn map_muse_error(error: muse_codes::Error) -> AgentError {
    match error {
        muse_codes::Error::BinaryNotFound { name } => AgentError::NotFound(format!(
            "muse binary `{name}` not found; install Muse Code or set a valid binary path"
        )),
        muse_codes::Error::Io(error) => AgentError::Io(format!("muse I/O: {error}")),
        muse_codes::Error::Protocol(message) => {
            AgentError::Protocol(format!("muse protocol: {message}"))
        }
        muse_codes::Error::ExitedEarly { code } => AgentError::Process(format!(
            "muse exited before the run completed (exit code {code:?})"
        )),
        muse_codes::Error::Json(error) => AgentError::Protocol(format!("muse JSON: {error}")),
    }
}

async fn drive_login(binary: String, shared: Arc<LoginShared>) {
    let mut flow = match DeviceLoginFlow::start_with_binary(&binary).await {
        Ok(flow) => flow,
        Err(error) => {
            shared.fail(format!("muse login could not start: {error}"));
            return;
        }
    };

    let wait = shared.remaining().min(Duration::from_secs(30));
    if wait.is_zero() {
        shared.fail("login timed out after 10 minutes");
        return;
    }

    let device = match tokio::time::timeout(wait, flow.device_code(wait)).await {
        Ok(Ok(device)) => device,
        Ok(Err(error)) => {
            shared.fail(format!(
                "muse login could not read the device code: {error}"
            ));
            return;
        }
        Err(_) => {
            shared.fail("muse login did not print a device code in time");
            return;
        }
    };

    shared.set_code_required(true);
    shared.set_awaiting(
        device.verification_url,
        device.code,
        "Open the URL and approve the device code in your browser.",
    );

    let remaining = shared.remaining();
    if remaining.is_zero() {
        shared.fail("login timed out after 10 minutes");
        return;
    }

    tokio::select! {
        result = flow.wait_approved(remaining) => {
            match result {
                Ok(()) => shared.complete("login complete"),
                Err(error) => shared.fail(format!("muse login failed: {error}")),
            }
        }
        _ = shared.cancelled_signal() => {
            // Dropping the future drops the flow, whose child is kill-on-drop.
            shared.cancelled_status();
        }
    }
}

#[cfg(test)]
mod delegated_tests {
    use super::*;

    #[test]
    fn deny_all_is_unsupported() {
        let error = MuseDelegatedPolicy::for_permission(Permission::DenyAll).expect_err("deny_all");
        assert!(matches!(error, AgentError::Unsupported(_)));
        assert!(error.to_string().contains("read"));
    }

    #[test]
    fn read_only_and_ask_disable_the_write_tool_set() {
        for permission in [Permission::ReadOnly, Permission::Ask] {
            let policy = MuseDelegatedPolicy::for_permission(permission).expect("policy");
            assert!(policy.read_only);
            assert_eq!(policy.permission, Permission::ReadOnly);
        }
        let allow = MuseDelegatedPolicy::for_permission(Permission::Allow).expect("allow");
        assert!(!allow.read_only);
        assert_eq!(allow.permission, Permission::Allow);
    }

    #[test]
    fn tool_results_and_usage_are_reported() {
        let result: muse_codes::ToolResult = serde_json::from_value(serde_json::json!({
            "kind": "tool_result", "command_id": "c1",
            "run_stream": { "kind": "run", "id": "r1" },
            "call_id": "call-1",
            "correlation_facts": { "outcome": "success", "tool_name": "read_file" },
            "text": "file contents"
        }))
        .expect("tool result");
        let event = format_tool_result(&result);
        assert!(event.starts_with("read_file("), "{event}");
        assert!(event.contains("success"), "{event}");

        let usage: muse_codes::RunUsage = serde_json::from_value(serde_json::json!({
            "kind": "run_usage", "command_id": "c1",
            "run_stream": { "kind": "exec.usage", "id": "s1" },
            "calls": 2, "completed_calls": 2, "failed_calls": 0, "cancelled_calls": 0,
            "children_included": false,
            "models": [
                { "model": "m1", "calls": 1, "input_tokens": 10, "cached_tokens": 1, "output_tokens": 3, "reasoning_tokens": 1 },
                { "model": "m2", "calls": 1, "input_tokens": 20, "cached_tokens": 2, "output_tokens": 4, "reasoning_tokens": 2 }
            ],
            "allowance": null
        }))
        .expect("usage");
        let usage = muse_usage(&usage);
        assert_eq!(usage.requests, 2);
        assert_eq!(usage.input_tokens, 33);
        assert_eq!(usage.output_tokens, 10);
    }
}
