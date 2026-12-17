//! Google Antigravity adapter (`antigravity-codes`).
//!
//! The runtime is the `localharness` binary shipped inside the
//! `google-antigravity` PyPI wheel; there is no CLI to install or version.
//! Detection only locates it and reports the tested wheel pin.
//!
//! # Reasoning constraints
//!
//! `HarnessOptions::harness_side_tools(HarnessSideTools::none())` disables
//! every harness-side tool (list/search/find/view/fetch, file edits, shell,
//! subagents, image generation, web search), so the harness can only talk.
//! `system_instructions` replaces its built-in identity with the profile
//! prompt, and one `send` is one text turn.
//!
//! The model needs credentials: this adapter reads `GEMINI_API_KEY` from the
//! environment (the harness's Gemini Developer API model config). Vertex ADC
//! is not wired yet; without a key the session start is a typed
//! [`AgentError::Auth`], not a silent failure.
//!
//! # Delegated constraints (S6)
//!
//! - `deny_all` / `read_only` / `ask`: `HarnessSideTools::none()` /
//!   `HarnessSideTools::read_only()`; `ask` runs read-only after the server's
//!   turn-level approval.
//! - `allow`: `HarnessSideTools::all()` (shell, file writes, subagents, web).
//! - `max_turns` is enforced across passes by the server; the harness has no
//!   per-turn step cap.
//! - `fork_from` resumes/creates the conversation by `cascade_id`; `fork()` is
//!   `Unsupported` because the harness has no fork.
//! - `SessionRequest.sandbox` is informational: the workspace is the cwd, not
//!   a container.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use antigravity_codes::protocol::{
    CustomSystemInstructions, CustomSystemInstructionsPart, HarnessSideTools, SystemInstructions,
};
use antigravity_codes::steps::StepKind;
use antigravity_codes::{Client, HarnessOptions, ModelBuilder};
use async_trait::async_trait;

use crate::process;
use crate::session;
use crate::{
    AgentBackend, AgentError, AgentSession, AgentVendor, AuthStatus, BackendSettings, Detection,
    HealthReport, LoginFlow, ModelInfo, Permission, SessionOutcome, SessionRequest, UsageInfo,
};

/// Environment variable that supplies the Gemini Developer API key.
const GEMINI_API_KEY_ENV: &str = "GEMINI_API_KEY";
const DEFAULT_ANTIGRAVITY_MODEL: &str = "gemini-flash-latest";

pub(crate) struct AntigravityBackend {
    settings: BackendSettings,
}

impl AntigravityBackend {
    pub(crate) fn new(settings: BackendSettings) -> Self {
        Self { settings }
    }
}

#[async_trait]
impl AgentBackend for AntigravityBackend {
    fn vendor(&self) -> AgentVendor {
        AgentVendor::Antigravity
    }

    fn settings(&self) -> &BackendSettings {
        &self.settings
    }

    async fn detect(&self) -> Detection {
        process::detect_vendor(AgentVendor::Antigravity, &self.settings.binary).await
    }

    async fn auth_status(&self) -> AuthStatus {
        AuthStatus {
            exposed: false,
            authenticated: false,
            identity: String::new(),
            plan: String::new(),
            detail: "not exposed by antigravity-codes; the localharness binary authenticates \
                     through its model configuration (Gemini API key or Vertex ADC), which ibis \
                     does not store"
                .to_string(),
        }
    }

    async fn login_start(&self) -> Result<LoginFlow, AgentError> {
        Err(AgentError::Unsupported(
            "antigravity-codes exposes no login flow; configure a Gemini API key or Vertex ADC \
             for the localharness model"
                .to_string(),
        ))
    }

    async fn login_status(&self, flow_id: &str) -> Result<LoginFlow, AgentError> {
        Err(AgentError::Unsupported(format!(
            "antigravity-codes exposes no login flow (id `{flow_id}`)"
        )))
    }

    async fn login_complete(&self, flow_id: &str, _code: &str) -> Result<LoginFlow, AgentError> {
        Err(AgentError::Unsupported(format!(
            "antigravity-codes exposes no login flow (id `{flow_id}`)"
        )))
    }

    async fn login_cancel(&self, flow_id: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported(format!(
            "antigravity-codes exposes no login flow (id `{flow_id}`)"
        )))
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, AgentError> {
        Err(AgentError::Unsupported(
            "antigravity-codes exposes no model catalog; the harness requires an explicit \
             ModelConfig (Gemini API key or Vertex ADC)"
                .to_string(),
        ))
    }

    async fn usage(&self) -> Result<Option<UsageInfo>, AgentError> {
        Err(AgentError::Unsupported(
            "antigravity-codes exposes no usage endpoint".to_string(),
        ))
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
}

/// Build the S5 reasoning session: harness-side tools off, one text turn.
pub(crate) async fn start_reasoning_session(
    backend: &dyn AgentBackend,
    req: SessionRequest,
) -> Result<Box<dyn AgentSession>, AgentError> {
    let settings = backend.settings();
    let binary = process::resolve_binary(AgentVendor::Antigravity, &settings.binary)?;
    let api_key = std::env::var(GEMINI_API_KEY_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AgentError::Auth(format!(
                "antigravity reasoning needs {GEMINI_API_KEY_ENV} for its Gemini model; set it in \
                 the environment or use another reasoning backend"
            ))
        })?;

    let model = if req.model.trim().is_empty() {
        DEFAULT_ANTIGRAVITY_MODEL.to_string()
    } else {
        req.model.trim().to_string()
    };

    let mut options = HarnessOptions::new()
        .binary(binary)
        .harness_side_tools(HarnessSideTools::none())
        .model(ModelBuilder::gemini(model, api_key));
    if !req.cwd.trim().is_empty() {
        options = options.workspace(req.cwd.trim());
    }
    if !req.prompt.trim().is_empty() {
        options = options.system_instructions(SystemInstructions {
            custom: Some(CustomSystemInstructions {
                part: vec![CustomSystemInstructionsPart {
                    text: Some(req.prompt.clone()),
                    ..Default::default()
                }],
            }),
            ..Default::default()
        });
    }

    let client = Client::launch(options)
        .await
        .map_err(map_antigravity_error)?;

    Ok(Box::new(AntigravityReasoningSession {
        id: format!(
            "antigravity-reasoning-{}-{}",
            std::process::id(),
            NEXT_REASONING_SESSION.fetch_add(1, Ordering::Relaxed)
        ),
        client: tokio::sync::Mutex::new(Some(client)),
        timeout: Duration::from_secs(req.timeout_secs.max(1)),
        aborted: AtomicBool::new(false),
    }))
}

static NEXT_REASONING_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct AntigravityReasoningSession {
    id: String,
    client: tokio::sync::Mutex<Option<Client>>,
    timeout: Duration,
    aborted: AtomicBool,
}

#[async_trait]
impl AgentSession for AntigravityReasoningSession {
    fn id(&self) -> &str {
        &self.id
    }

    async fn run(&self, prompt: &str) -> Result<SessionOutcome, AgentError> {
        if self.aborted.load(Ordering::SeqCst) {
            return Err(AgentError::Denied(
                "antigravity reasoning session was aborted".to_string(),
            ));
        }

        let mut guard = self.client.lock().await;
        let client = guard.as_mut().ok_or_else(|| {
            AgentError::Denied("antigravity reasoning session was aborted".to_string())
        })?;

        let deadline = Instant::now() + self.timeout;
        let mut text = String::new();
        let mut seen = std::collections::HashSet::new();
        let mut tool_events = Vec::new();

        let turn_result = {
            let mut turn = client.send(prompt).await.map_err(map_antigravity_error)?;
            loop {
                if self.aborted.load(Ordering::SeqCst) {
                    break Err(AgentError::Denied(
                        "antigravity reasoning session was aborted".to_string(),
                    ));
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break Err(AgentError::Timeout(format!(
                        "antigravity turn did not finish within {:?}",
                        self.timeout
                    )));
                }
                match tokio::time::timeout(remaining.min(Duration::from_secs(1)), turn.next_step())
                    .await
                {
                    Err(_) => continue,
                    Ok(Ok(Some(step))) => {
                        if step.is_final() && seen.insert(step.id()) {
                            if matches!(step.kind, StepKind::Message | StepKind::Finish) {
                                if let Some(fragment) = step.user_facing_text() {
                                    text.push_str(fragment);
                                }
                            } else if is_tool_step(step.kind) {
                                tool_events.push(format!("{:?}", step.kind));
                            }
                        }
                    }
                    Ok(Ok(None)) => break Ok(()),
                    Ok(Err(error)) => break Err(map_antigravity_error(error)),
                }
            }
        };

        let usage = guard.as_ref().and_then(|client| {
            client.usage().map(|usage| UsageInfo {
                requests: 1,
                input_tokens: usage.prompt_token_count.unwrap_or(0),
                output_tokens: usage.candidates_token_count.unwrap_or(0),
                quota: String::new(),
                detail: "antigravity usage metadata".to_string(),
                ..UsageInfo::default()
            })
        });

        if let Err(error) = turn_result {
            if let Some(mut client) = guard.take() {
                let _ = client.cancel().await;
                let _ = client.shutdown().await;
            }
            return Err(error);
        }

        Ok(SessionOutcome {
            session_id: self.id.clone(),
            text,
            turns: 1,
            usage,
            tool_events,
        })
    }

    async fn abort(&self) -> Result<(), AgentError> {
        self.aborted.store(true, Ordering::SeqCst);
        let mut guard = self.client.lock().await;
        if let Some(mut client) = guard.take() {
            let _ = client.cancel().await;
            let _ = client.shutdown().await;
        }
        Ok(())
    }

    async fn fork(&self) -> Result<Box<dyn AgentSession>, AgentError> {
        Err(AgentError::Unsupported(
            "antigravity reasoning sessions are single-use; delegated-run forks land in S6"
                .to_string(),
        ))
    }
}

fn is_tool_step(kind: StepKind) -> bool {
    matches!(
        kind,
        StepKind::ListDirectory
            | StepKind::FindFile
            | StepKind::SearchDirectory
            | StepKind::ViewFile
            | StepKind::CreateFile
            | StepKind::EditFile
            | StepKind::RunCommand
            | StepKind::InvokeSubagent
            | StepKind::GenerateImage
            | StepKind::SearchWeb
            | StepKind::ReadUrlContent
            | StepKind::McpTool
            | StepKind::CustomTool
    )
}

/// Delegated (S6) policy: which harness-side tool set is enabled.
#[derive(Debug, Clone, PartialEq)]
struct AntigravityDelegatedPolicy {
    /// Effective policy (an `ask` turn-level approval runs as `read_only`).
    permission: Permission,
    tools: HarnessSideTools,
}

impl AntigravityDelegatedPolicy {
    fn for_permission(permission: Permission) -> Self {
        match permission {
            Permission::DenyAll => Self {
                permission,
                tools: HarnessSideTools::none(),
            },
            // `ask` is approved by the server before the session starts.
            Permission::ReadOnly | Permission::Ask => Self {
                permission: Permission::ReadOnly,
                tools: HarnessSideTools::read_only(),
            },
            Permission::Allow => Self {
                permission,
                tools: HarnessSideTools::all(),
            },
        }
    }
}

/// Build the S6 delegated session: one `send` turn under the policy's
/// harness-side tool set. `max_turns` is enforced across passes by the server;
/// the harness has no per-turn step cap.
pub(crate) async fn start_delegated_session(
    backend: &dyn AgentBackend,
    req: SessionRequest,
) -> Result<Box<dyn AgentSession>, AgentError> {
    let settings = backend.settings();
    let binary = process::resolve_binary(AgentVendor::Antigravity, &settings.binary)?;
    let api_key = std::env::var(GEMINI_API_KEY_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AgentError::Auth(format!(
                "antigravity delegated runs need {GEMINI_API_KEY_ENV} for the Gemini model; set it \
                 in the environment or use another backend"
            ))
        })?;
    let policy = AntigravityDelegatedPolicy::for_permission(req.permission);
    let model = if req.model.trim().is_empty() {
        DEFAULT_ANTIGRAVITY_MODEL.to_string()
    } else {
        req.model.trim().to_string()
    };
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

    let mut options = HarnessOptions::new()
        .binary(binary)
        .harness_side_tools(policy.tools.clone())
        .model(ModelBuilder::gemini(model, api_key))
        // A stable storage directory makes `cascade_id` resumable across
        // passes; it stays outside the repository.
        .storage_directory(std::env::temp_dir().join("ibis-antigravity-sessions"))
        .cascade_id(session_id.clone());
    if !req.cwd.trim().is_empty() {
        options = options.workspace(req.cwd.trim());
    }

    let client = Client::launch(options)
        .await
        .map_err(map_antigravity_error)?;
    tracing::debug!(
        session = %session_id,
        policy = policy.permission.as_str(),
        "started antigravity delegated session"
    );

    Ok(Box::new(AntigravityDelegatedSession {
        id: session_id,
        client: tokio::sync::Mutex::new(Some(client)),
        policy,
        timeout: Duration::from_secs(req.timeout_secs.max(1)),
        aborted: AtomicBool::new(false),
    }))
}

static NEXT_DELEGATED_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct AntigravityDelegatedSession {
    id: String,
    client: tokio::sync::Mutex<Option<Client>>,
    policy: AntigravityDelegatedPolicy,
    timeout: Duration,
    aborted: AtomicBool,
}

#[async_trait]
impl AgentSession for AntigravityDelegatedSession {
    fn id(&self) -> &str {
        &self.id
    }

    async fn run(&self, prompt: &str) -> Result<SessionOutcome, AgentError> {
        if self.aborted.load(Ordering::SeqCst) {
            return Err(AgentError::Denied(
                "antigravity delegated session was aborted".to_string(),
            ));
        }

        let mut guard = self.client.lock().await;
        let client = guard.as_mut().ok_or_else(|| {
            AgentError::Denied("antigravity delegated session was aborted".to_string())
        })?;

        let deadline = Instant::now() + self.timeout;
        let mut text = String::new();
        let mut seen = HashSet::new();
        let mut tool_events = Vec::new();

        let turn_result = {
            let mut turn = client.send(prompt).await.map_err(map_antigravity_error)?;
            loop {
                if self.aborted.load(Ordering::SeqCst) {
                    break Err(AgentError::Denied(
                        "antigravity delegated session was aborted".to_string(),
                    ));
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break Err(AgentError::Timeout(format!(
                        "antigravity turn did not finish within {:?}",
                        self.timeout
                    )));
                }
                match tokio::time::timeout(remaining.min(Duration::from_secs(1)), turn.next_step())
                    .await
                {
                    Err(_) => continue,
                    Ok(Ok(Some(step))) => {
                        if step.is_final() && seen.insert(step.id()) {
                            if matches!(step.kind, StepKind::Message | StepKind::Finish) {
                                if let Some(fragment) = step.user_facing_text() {
                                    text.push_str(fragment);
                                }
                            } else if is_tool_step(step.kind) {
                                tool_events.push(format!(
                                    "{}({}) {:?}",
                                    delegated_tool_name(step.kind),
                                    step.id(),
                                    step.state
                                ));
                            }
                        }
                    }
                    Ok(Ok(None)) => break Ok(()),
                    Ok(Err(error)) => break Err(map_antigravity_error(error)),
                }
            }
        };

        let usage = guard.as_ref().and_then(|client| {
            client.usage().map(|usage| UsageInfo {
                requests: 1,
                input_tokens: usage.prompt_token_count.unwrap_or(0),
                output_tokens: usage.candidates_token_count.unwrap_or(0),
                quota: String::new(),
                detail: format!(
                    "antigravity usage ({} tool set)",
                    self.policy.permission.as_str()
                ),
                ..UsageInfo::default()
            })
        });

        if let Err(error) = turn_result {
            if let Some(mut client) = guard.take() {
                let _ = client.cancel().await;
                let _ = client.shutdown().await;
            }
            return Err(error);
        }

        Ok(SessionOutcome {
            session_id: self.id.clone(),
            text,
            turns: 1,
            usage,
            tool_events,
        })
    }

    async fn abort(&self) -> Result<(), AgentError> {
        self.aborted.store(true, Ordering::SeqCst);
        let mut guard = self.client.lock().await;
        if let Some(mut client) = guard.take() {
            let _ = client.cancel().await;
            let _ = client.shutdown().await;
        }
        Ok(())
    }

    async fn fork(&self) -> Result<Box<dyn AgentSession>, AgentError> {
        Err(AgentError::Unsupported(format!(
            "antigravity session `{}`: the localharness has no fork; use `fork_from` with the \
             cascade id to resume it",
            self.id
        )))
    }
}

fn delegated_tool_name(kind: StepKind) -> &'static str {
    match kind {
        StepKind::ListDirectory => "list_dir",
        StepKind::FindFile => "find",
        StepKind::SearchDirectory => "search",
        StepKind::ViewFile => "view_file",
        StepKind::CreateFile => "write_file",
        StepKind::EditFile => "edit_file",
        StepKind::RunCommand => "bash",
        StepKind::InvokeSubagent => "subagent",
        StepKind::GenerateImage => "generate_image",
        StepKind::SearchWeb => "websearch",
        // `fetch` is in the server's read-tool classifier.
        StepKind::ReadUrlContent => "fetch",
        StepKind::McpTool => "mcp",
        StepKind::CustomTool => "custom_tool",
        _ => "tool",
    }
}

fn map_antigravity_error(error: antigravity_codes::Error) -> AgentError {
    use antigravity_codes::Error;
    let message = error.to_string();
    match error {
        Error::HarnessNotFound => AgentError::NotFound(
            "antigravity harness not found; install the `google-antigravity` wheel (PyPI) or set \
             ANTIGRAVITY_HARNESS_PATH"
                .to_string(),
        ),
        Error::HarnessNotExecutable { .. } => {
            AgentError::NotFound(format!("antigravity harness is not executable: {message}"))
        }
        Error::Io(error) => AgentError::Io(format!("antigravity I/O: {error}")),
        Error::HandshakeFailed { .. } | Error::Handshake(_) => {
            AgentError::Process(format!("antigravity handshake failed: {message}"))
        }
        Error::WebSocketUnreachable { .. } | Error::WebSocket(_) => {
            AgentError::Process(format!("antigravity websocket: {message}"))
        }
        Error::Decode { .. } => AgentError::Protocol(format!("antigravity decode: {message}")),
        Error::SessionClosed => AgentError::Process("antigravity session closed".to_string()),
        Error::Turn { .. } => AgentError::Protocol(format!("antigravity turn: {message}")),
        _ => AgentError::Process(format!("antigravity: {message}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn auth_status_is_honest_about_the_sdk_gap() {
        let backend =
            AntigravityBackend::new(BackendSettings::for_vendor(AgentVendor::Antigravity));
        let auth = backend.auth_status().await;
        assert!(!auth.exposed);
        assert!(!auth.authenticated);
        assert!(auth.detail.contains("not exposed by antigravity-codes"));
    }

    #[test]
    fn every_tool_step_is_classified_as_a_tool() {
        for kind in [
            StepKind::ListDirectory,
            StepKind::FindFile,
            StepKind::SearchDirectory,
            StepKind::ViewFile,
            StepKind::CreateFile,
            StepKind::EditFile,
            StepKind::RunCommand,
            StepKind::InvokeSubagent,
            StepKind::GenerateImage,
            StepKind::SearchWeb,
            StepKind::ReadUrlContent,
            StepKind::McpTool,
            StepKind::CustomTool,
        ] {
            assert!(is_tool_step(kind), "{kind:?} must count as a tool");
        }
        for kind in [
            StepKind::Message,
            StepKind::Finish,
            StepKind::Compaction,
            StepKind::Error,
            StepKind::ToolConfirmationRequest,
            StepKind::QuestionsRequest,
        ] {
            assert!(
                !is_tool_step(kind),
                "{kind:?} must not count as an executed tool"
            );
        }
    }

    #[test]
    fn missing_harness_maps_to_not_found() {
        let error = map_antigravity_error(antigravity_codes::Error::HarnessNotFound);
        assert!(matches!(error, AgentError::NotFound(_)));
        assert!(error.to_string().contains("google-antigravity"));
    }

    #[test]
    fn turn_failures_map_to_protocol_errors() {
        let error = map_antigravity_error(antigravity_codes::Error::Turn {
            message: "model quota exhausted".to_string(),
        });
        assert!(matches!(error, AgentError::Protocol(_)));
        assert!(error.to_string().contains("quota"));
    }
}

#[cfg(test)]
mod delegated_tests {
    use super::*;

    #[test]
    fn delegated_tool_names_are_audit_friendly() {
        assert_eq!(delegated_tool_name(StepKind::ReadUrlContent), "fetch");
        assert_eq!(delegated_tool_name(StepKind::ListDirectory), "list_dir");
        assert_eq!(delegated_tool_name(StepKind::ViewFile), "view_file");
        assert_eq!(delegated_tool_name(StepKind::SearchDirectory), "search");
        assert_eq!(delegated_tool_name(StepKind::RunCommand), "bash");
        assert_eq!(delegated_tool_name(StepKind::EditFile), "edit_file");
        assert_eq!(delegated_tool_name(StepKind::McpTool), "mcp");
        assert_eq!(delegated_tool_name(StepKind::Message), "tool");
    }

    #[test]
    fn delegated_policy_maps_the_harness_tool_sets() {
        assert_eq!(
            AntigravityDelegatedPolicy::for_permission(Permission::DenyAll).tools,
            HarnessSideTools::none()
        );
        let read_only = AntigravityDelegatedPolicy::for_permission(Permission::ReadOnly);
        assert_eq!(read_only.tools, HarnessSideTools::read_only());
        let ask = AntigravityDelegatedPolicy::for_permission(Permission::Ask);
        assert_eq!(ask.permission, Permission::ReadOnly);
        assert_eq!(ask.tools, HarnessSideTools::read_only());
        assert_eq!(
            AntigravityDelegatedPolicy::for_permission(Permission::Allow).tools,
            HarnessSideTools::all()
        );
    }
}
