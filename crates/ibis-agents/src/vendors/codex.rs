//! OpenAI Codex adapter (`codex-codes`).
//!
//! # Reasoning constraints
//!
//! A reasoning session starts an ephemeral app-server thread with
//! `approvalPolicy = never` and `sandbox = read-only`; each turn repeats
//! `sandboxPolicy = readOnly` (network off) and `approvalPolicy = never`.
//! `baseInstructions` carries the profile's system prompt, so the built-in
//! Codex prompt is replaced rather than extended.
//!
//! The adapter records `commandExecution`, `fileChange`, `mcpToolCall`, and
//! `webSearch` items as executed tools; the reasoning provider turns any of
//! them into a hard error under a deny-all profile. Approval requests are
//! rejected explicitly (with `never` they should not arrive). Live
//! verification is pinned to the tested CLI version; an older app-server is a
//! protocol error, not a silent degradation.
//!
//! # Delegated constraints (S6)
//!
//! - `deny_all` / `read_only` / `ask`: `sandbox=read-only`,
//!   `approvalPolicy=never`; `deny_all` adds a "no tools" developer
//!   instruction. Codex has no no-tools sandbox, so the server's post-turn
//!   audit is the hard gate for `deny_all`.
//! - `allow`: `sandbox=workspace-write` (network on). `dangerFullAccess` is
//!   never selected.
//! - `max_turns` bounds the number of `run` calls (one `run` = one app-server
//!   turn); the app-server has no per-turn step cap.
//! - Delegated threads are `ephemeral=false` so the checkpoint id is
//!   resumable; `fork_from` uses `thread/resume`, `fork()` uses `thread/fork`.
//! - `SessionRequest.sandbox` is informational; the permission policy selects
//!   the sandbox mode.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use codex_codes::auth_local::{auth_json_path, auth_status_local, LocalAuthStatus};
use codex_codes::{
    Account, AppServerBuilder, AskForApproval, AsyncClient, CancelLoginAccountParams, CodexModel,
    CommandExecutionStatus, LoginAccountParams, LoginAccountResponse, McpToolCallStatus,
    Notification, PatchApplyStatus, SandboxMode, SandboxPolicy, ServerMessage, ThreadForkParams,
    ThreadItemPayload, ThreadResumeParams, ThreadStartParams, TurnInterruptParams, TurnStartParams,
    TurnStatus, UserInput,
};

use crate::login::{LoginShared, LoginSlot};
use crate::process;
use crate::session;
use crate::{
    AgentBackend, AgentError, AgentSession, AgentVendor, AuthStatus, BackendSettings, Detection,
    HealthReport, LoginFlow, ModelInfo, Permission, SessionOutcome, SessionRequest, UsageInfo,
};

pub(crate) struct CodexBackend {
    settings: BackendSettings,
    login: LoginSlot,
}

impl CodexBackend {
    pub(crate) fn new(settings: BackendSettings) -> Self {
        Self {
            settings,
            login: LoginSlot::new(),
        }
    }

    /// Live `account/read` fallback for when the local credential file is
    /// unreadable. Bounded and best-effort; the local file is the fast path.
    async fn account_read_live(&self) -> Option<AuthStatus> {
        let binary = self.settings.binary.clone();
        let probe = tokio::time::timeout(Duration::from_secs(5), async move {
            let mut client = AsyncClient::start_with(AppServerBuilder::new().command(binary))
                .await
                .ok()?;
            let response = client.account_read(&Default::default()).await.ok()?;
            let _ = client.shutdown().await;
            Some(response)
        })
        .await;

        let response = probe.ok().flatten()?;
        Some(match response.account {
            Some(Account::Chatgpt {
                email,
                plan_type,
                workspace_name,
            }) => AuthStatus {
                exposed: true,
                authenticated: true,
                identity: email.or(workspace_name).unwrap_or_default(),
                plan: serde_json::to_value(plan_type)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_string))
                    .unwrap_or_default(),
                detail: "live codex account/read (ChatGPT)".to_string(),
            },
            Some(Account::ApiKey) => AuthStatus {
                exposed: true,
                authenticated: true,
                identity: String::new(),
                plan: "api_key".to_string(),
                detail: "live codex account/read (API key)".to_string(),
            },
            Some(Account::AmazonBedrock { .. }) => AuthStatus {
                exposed: true,
                authenticated: true,
                identity: String::new(),
                plan: "amazon_bedrock".to_string(),
                detail: "live codex account/read (Amazon Bedrock)".to_string(),
            },
            Some(Account::Gcp) => AuthStatus {
                exposed: true,
                authenticated: true,
                identity: String::new(),
                plan: "gcp".to_string(),
                detail: "live codex account/read (GCP)".to_string(),
            },
            None => AuthStatus {
                exposed: true,
                authenticated: false,
                identity: String::new(),
                plan: String::new(),
                detail: "live codex account/read returned no account".to_string(),
            },
        })
    }
}

#[async_trait]
impl AgentBackend for CodexBackend {
    fn vendor(&self) -> AgentVendor {
        AgentVendor::Codex
    }

    fn settings(&self) -> &BackendSettings {
        &self.settings
    }

    async fn detect(&self) -> Detection {
        process::detect_vendor(AgentVendor::Codex, &self.settings.binary).await
    }

    /// Cheap status from the CLI's own credential file. The live
    /// `account/read` path is exercised by [`Self::usage`], which already has
    /// to stand up the app-server.
    async fn auth_status(&self) -> AuthStatus {
        let path = auth_json_path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "~/.codex/auth.json".to_string());

        match auth_status_local() {
            Ok(status) => {
                let LocalAuthStatus {
                    logged_in,
                    auth_mode,
                    email,
                    plan_type,
                    account_id,
                    ..
                } = status;
                let identity = email.or(account_id).unwrap_or_default();
                let plan = plan_type.unwrap_or_default();
                let detail = if logged_in {
                    format!(
                        "local credential file {path} (mode {})",
                        auth_mode.unwrap_or_else(|| "unknown".to_string())
                    )
                } else {
                    format!("no local credential at {path}; run `codex login`")
                };
                AuthStatus {
                    exposed: true,
                    authenticated: logged_in,
                    identity,
                    plan,
                    detail,
                }
            }
            Err(error) => match self.account_read_live().await {
                Some(status) => status,
                None => AuthStatus {
                    exposed: true,
                    detail: format!(
                        "codex-codes local auth read failed: {error}; live account/read also \
                         unavailable"
                    ),
                    ..AuthStatus::default()
                },
            },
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
        Ok(CodexModel::known()
            .iter()
            .map(|model| ModelInfo {
                id: model.cli_arg().to_string(),
                label: model.display_name().to_string(),
            })
            .collect())
    }

    /// Account-wide token activity + rate-limit windows from the app-server.
    async fn usage(&self) -> Result<Option<UsageInfo>, AgentError> {
        let local = auth_status_local()
            .map_err(|error| AgentError::Auth(format!("cannot read codex credential: {error}")))?;
        if !local.logged_in {
            return Ok(None);
        }

        let binary = self.settings.binary.clone();
        let probe = tokio::time::timeout(Duration::from_secs(20), async move {
            let mut client = AsyncClient::start_with(AppServerBuilder::new().command(binary))
                .await
                .map_err(|error| {
                    AgentError::Process(format!("codex app-server failed to start: {error}"))
                })?;
            let usage = match client.account_usage_read().await {
                Ok(usage) => usage,
                Err(error) => {
                    let message = error.to_string();
                    let _ = client.shutdown().await;
                    // API-key accounts cannot read token usage; that is an
                    // absent surface, not a failure.
                    if message
                        .to_lowercase()
                        .contains("chatgpt authentication required")
                    {
                        return Ok(None);
                    }
                    return Err(AgentError::Protocol(format!(
                        "codex account/usage/read failed: {message}"
                    )));
                }
            };
            let limits = client
                .account_rate_limits_read(Default::default())
                .await
                .ok();
            let _ = client.shutdown().await;
            Ok::<_, AgentError>(Some((usage, limits)))
        })
        .await;

        let (usage, limits) = match probe {
            Ok(Ok(Some(value))) => value,
            Ok(Ok(None)) => return Ok(None),
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(AgentError::Timeout(
                    "codex usage probe timed out after 20 s".to_string(),
                ));
            }
        };

        let lifetime = usage.summary.lifetime_tokens;
        let recent: i64 = usage
            .daily_usage_buckets
            .as_ref()
            .map(|buckets| {
                buckets
                    .iter()
                    .rev()
                    .take(7)
                    .map(|bucket| bucket.tokens)
                    .sum()
            })
            .unwrap_or(0);
        let quota = limits
            .and_then(|limits| serde_json::to_string(&limits.rate_limits).ok())
            .map(|raw| process::truncate(&raw, 300))
            .unwrap_or_default();
        let detail = match lifetime {
            Some(total) => format!(
                "codex account/usage/read reports {total} lifetime tokens; last 7 daily buckets \
                 total {recent} tokens; per-direction counts are not exposed"
            ),
            None => "codex account/usage/read returned no lifetime total".to_string(),
        };

        Ok(Some(UsageInfo {
            requests: 0,
            input_tokens: 0,
            output_tokens: 0,
            quota,
            detail,
            ..UsageInfo::default()
        }))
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

/// Build the S5 reasoning session: ephemeral thread, read-only sandbox,
/// approvals never.
pub(crate) async fn start_reasoning_session(
    backend: &dyn AgentBackend,
    req: SessionRequest,
) -> Result<Box<dyn AgentSession>, AgentError> {
    let settings = backend.settings();
    let binary = process::resolve_binary(AgentVendor::Codex, &settings.binary)?;
    let cwd = req.cwd.trim().to_string();

    let mut builder = AppServerBuilder::new().command(binary);
    if !cwd.is_empty() {
        builder = builder.working_directory(&cwd);
    }
    let mut client = AsyncClient::start_with(builder)
        .await
        .map_err(map_codex_error)?;

    let response = client
        .thread_start(&reasoning_thread_params(&cwd, &req.model, &req.prompt))
        .await
        .map_err(map_codex_error)?;

    let thread_id = response.thread.id;
    tracing::debug!(thread = %thread_id, "started codex reasoning thread");

    Ok(Box::new(CodexReasoningSession {
        id: format!(
            "codex-reasoning-{}-{}",
            std::process::id(),
            NEXT_REASONING_SESSION.fetch_add(1, Ordering::Relaxed)
        ),
        thread_id,
        turn_id: tokio::sync::Mutex::new(None),
        client: tokio::sync::Mutex::new(Some(client)),
        timeout: Duration::from_secs(req.timeout_secs.max(1)),
        aborted: AtomicBool::new(false),
    }))
}

/// Thread creation constraints. Kept separate so a unit test can pin the wire
/// shape without spawning the app-server.
fn reasoning_thread_params(cwd: &str, model: &str, instructions: &str) -> ThreadStartParams {
    ThreadStartParams {
        approval_policy: Some(AskForApproval::Never),
        sandbox: Some(SandboxMode::Read_only),
        cwd: (!cwd.trim().is_empty()).then(|| cwd.trim().to_string()),
        model: (!model.trim().is_empty()).then(|| model.trim().to_string()),
        base_instructions: (!instructions.trim().is_empty()).then(|| instructions.to_string()),
        ephemeral: Some(true),
        ..Default::default()
    }
}

/// Per-turn constraints: read-only sandbox, network off, approvals never.
fn reasoning_turn_params(thread_id: &str, prompt: &str) -> TurnStartParams {
    TurnStartParams {
        thread_id: thread_id.to_string(),
        input: vec![UserInput::Text {
            text: prompt.to_string(),
            text_elements: None,
        }],
        sandbox_policy: Some(SandboxPolicy::ReadOnly {
            network_access: Some(false),
        }),
        approval_policy: Some(AskForApproval::Never),
        ..Default::default()
    }
}

static NEXT_REASONING_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct CodexReasoningSession {
    id: String,
    thread_id: String,
    turn_id: tokio::sync::Mutex<Option<String>>,
    client: tokio::sync::Mutex<Option<AsyncClient>>,
    timeout: Duration,
    aborted: AtomicBool,
}

#[async_trait]
impl AgentSession for CodexReasoningSession {
    fn id(&self) -> &str {
        &self.id
    }

    async fn run(&self, prompt: &str) -> Result<SessionOutcome, AgentError> {
        if self.aborted.load(Ordering::SeqCst) {
            return Err(AgentError::Denied(
                "codex reasoning session was aborted".to_string(),
            ));
        }

        let mut guard = self.client.lock().await;
        let client = guard
            .as_mut()
            .ok_or_else(|| AgentError::Denied("codex reasoning session was aborted".to_string()))?;

        let turn = client
            .turn_start(&reasoning_turn_params(&self.thread_id, prompt))
            .await
            .map_err(map_codex_error)?;
        let turn_id = turn.turn.id;
        *self.turn_id.lock().await = Some(turn_id.clone());

        let deadline = Instant::now() + self.timeout;
        let mut text = String::new();
        let mut tool_events = Vec::new();
        let mut usage = None;

        loop {
            if self.aborted.load(Ordering::SeqCst) {
                let _ = client
                    .turn_interrupt(&TurnInterruptParams {
                        thread_id: self.thread_id.clone(),
                        turn_id: turn_id.clone(),
                    })
                    .await;
                return Err(AgentError::Denied(
                    "codex reasoning session was aborted".to_string(),
                ));
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let _ = client
                    .turn_interrupt(&TurnInterruptParams {
                        thread_id: self.thread_id.clone(),
                        turn_id: turn_id.clone(),
                    })
                    .await;
                return Err(AgentError::Timeout(format!(
                    "codex turn `{turn_id}` did not finish within {:?}",
                    self.timeout
                )));
            }

            match tokio::time::timeout(remaining.min(Duration::from_secs(1)), client.next_message())
                .await
            {
                Err(_) => continue,
                Ok(Ok(Some(ServerMessage::Notification(notification)))) => match notification {
                    Notification::ItemCompleted(item) => {
                        let payload = item.item.payload;
                        if let ThreadItemPayload::AgentMessage { text: message, .. } = &payload {
                            text = message.clone();
                        } else if let Some(event) = codex_tool_event(&payload) {
                            tool_events.push(event);
                        }
                    }
                    Notification::ThreadTokenUsageUpdated(update) => {
                        usage = Some(UsageInfo {
                            requests: 1,
                            input_tokens: u64::try_from(update.token_usage.total.input_tokens)
                                .unwrap_or(0),
                            output_tokens: u64::try_from(update.token_usage.total.output_tokens)
                                .unwrap_or(0),
                            quota: String::new(),
                            detail: "codex thread token usage".to_string(),
                            ..UsageInfo::default()
                        });
                    }
                    Notification::TurnCompleted(completed) => {
                        return match completed.turn.status {
                            TurnStatus::Completed => Ok(SessionOutcome {
                                session_id: self.thread_id.clone(),
                                text,
                                turns: 1,
                                usage,
                                tool_events,
                            }),
                            TurnStatus::Interrupted => {
                                Err(AgentError::Denied("codex turn was interrupted".to_string()))
                            }
                            TurnStatus::Failed => Err(AgentError::Protocol(format!(
                                "codex turn failed: {}",
                                completed
                                    .turn
                                    .error
                                    .map(|error| error.message)
                                    .unwrap_or_else(|| "no error detail".to_string())
                            ))),
                            TurnStatus::InProgress => continue,
                        };
                    }
                    Notification::Error(error) => {
                        // The app-server retries transient stream failures
                        // itself (`will_retry: true`); only a terminal error
                        // fails the reasoning call.
                        if error.will_retry {
                            tracing::warn!(
                                message = %error.error.message,
                                "codex reported a retryable error; waiting for the retry"
                            );
                        } else {
                            return Err(AgentError::Protocol(format!(
                                "codex error notification: {}",
                                error.error.message
                            )));
                        }
                    }
                    _ => {}
                },
                Ok(Ok(Some(ServerMessage::Request { id, request }))) => {
                    // With `never` no approval should arrive; if one does,
                    // refuse it instead of hanging the turn.
                    tracing::warn!(
                        method = request.method(),
                        "codex requested an approval during reasoning; denying"
                    );
                    let _ = client
                        .respond_error(id, -32000, "ibis reasoning denies tool approvals")
                        .await;
                }
                Ok(Ok(None)) => {
                    return Err(AgentError::Process(
                        "codex app-server closed before the turn completed".to_string(),
                    ));
                }
                Ok(Err(error)) => return Err(map_codex_error(error)),
            }
        }
    }

    async fn abort(&self) -> Result<(), AgentError> {
        self.aborted.store(true, Ordering::SeqCst);
        let turn_id = self.turn_id.lock().await.clone();
        let mut guard = self.client.lock().await;
        if let Some(mut client) = guard.take() {
            if let Some(turn_id) = turn_id {
                let _ = client
                    .turn_interrupt(&TurnInterruptParams {
                        thread_id: self.thread_id.clone(),
                        turn_id,
                    })
                    .await;
            }
            let _ = client.shutdown().await;
        }
        Ok(())
    }

    async fn fork(&self) -> Result<Box<dyn AgentSession>, AgentError> {
        Err(AgentError::Unsupported(
            "codex reasoning sessions are single-use; delegated-run forks land in S6".to_string(),
        ))
    }
}

/// Delegated (S6) sandbox policy. `dangerFullAccess` is never selected.
#[derive(Debug, Clone, PartialEq)]
struct CodexDelegatedPolicy {
    /// Effective policy (an `ask` turn-level approval runs as `read_only`).
    permission: Permission,
    sandbox: SandboxMode,
    sandbox_policy: SandboxPolicy,
}

impl CodexDelegatedPolicy {
    fn for_permission(permission: Permission) -> Self {
        match permission {
            // Codex has no "no tools" mode: the read-only sandbox still allows
            // reads. `deny_all` is mapped to the most restrictive sandbox and
            // the server's post-turn audit rejects any reported tool event.
            Permission::DenyAll => Self {
                permission,
                sandbox: SandboxMode::Read_only,
                sandbox_policy: SandboxPolicy::ReadOnly {
                    network_access: Some(false),
                },
            },
            Permission::ReadOnly | Permission::Ask => Self {
                permission: Permission::ReadOnly,
                sandbox: SandboxMode::Read_only,
                sandbox_policy: SandboxPolicy::ReadOnly {
                    network_access: Some(false),
                },
            },
            Permission::Allow => Self {
                permission,
                sandbox: SandboxMode::Workspace_write,
                sandbox_policy: SandboxPolicy::WorkspaceWrite {
                    exclude_slash_tmp: None,
                    exclude_tmpdir_env_var: None,
                    network_access: Some(true),
                    writable_roots: None,
                },
            },
        }
    }
}

/// Build the S6 delegated session: a persisted app-server thread under the
/// requested sandbox policy, one turn per `run`.
pub(crate) async fn start_delegated_session(
    backend: &dyn AgentBackend,
    req: SessionRequest,
) -> Result<Box<dyn AgentSession>, AgentError> {
    let settings = backend.settings();
    let binary = process::resolve_binary(AgentVendor::Codex, &settings.binary)?;
    let cwd = req.cwd.trim().to_string();
    let policy = CodexDelegatedPolicy::for_permission(req.permission);

    let mut builder = AppServerBuilder::new().command(binary);
    if !cwd.is_empty() {
        builder = builder.working_directory(&cwd);
    }
    let mut client = AsyncClient::start_with(builder)
        .await
        .map_err(map_codex_error)?;

    let fork_from = req
        .fork_from
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let thread_id = if let Some(source) = fork_from {
        client
            .thread_resume(&delegated_resume_params(source, &cwd, &req.model, &policy))
            .await
            .map_err(map_codex_error)?
            .thread
            .id
    } else {
        client
            .thread_start(&delegated_thread_params(&cwd, &req.model, &policy))
            .await
            .map_err(map_codex_error)?
            .thread
            .id
    };
    tracing::debug!(
        thread = %thread_id,
        policy = policy.permission.as_str(),
        "started codex delegated thread"
    );

    Ok(Box::new(CodexDelegatedSession {
        id: format!(
            "codex-delegated-{}-{}",
            std::process::id(),
            NEXT_DELEGATED_SESSION.fetch_add(1, Ordering::Relaxed)
        ),
        thread_id,
        cwd,
        model: req.model.clone(),
        policy,
        turn_id: tokio::sync::Mutex::new(None),
        client: Arc::new(tokio::sync::Mutex::new(Some(client))),
        timeout: Duration::from_secs(req.timeout_secs.max(1)),
        max_turns: req.max_turns.max(2),
        runs: AtomicU32::new(0),
        aborted: AtomicBool::new(false),
    }))
}

fn delegated_thread_params(
    cwd: &str,
    model: &str,
    policy: &CodexDelegatedPolicy,
) -> ThreadStartParams {
    ThreadStartParams {
        approval_policy: Some(AskForApproval::Never),
        sandbox: Some(policy.sandbox.clone()),
        cwd: (!cwd.trim().is_empty()).then(|| cwd.trim().to_string()),
        model: (!model.trim().is_empty()).then(|| model.trim().to_string()),
        developer_instructions: delegated_instructions(policy),
        // Delegated threads must survive the pass so the checkpoint's
        // session id can be resumed by the next pass.
        ephemeral: Some(false),
        ..Default::default()
    }
}

/// Codex has no "no tools" sandbox; under `deny_all` add a soft instruction on
/// top of the read-only sandbox. The server's post-turn audit is the hard gate.
fn delegated_instructions(policy: &CodexDelegatedPolicy) -> Option<String> {
    (policy.permission == Permission::DenyAll)
        .then(|| "You must not use any tools; answer in plain text only.".to_string())
}

fn delegated_resume_params(
    thread_id: &str,
    cwd: &str,
    model: &str,
    policy: &CodexDelegatedPolicy,
) -> ThreadResumeParams {
    ThreadResumeParams {
        approval_policy: Some(AskForApproval::Never),
        sandbox: Some(policy.sandbox.clone()),
        cwd: (!cwd.trim().is_empty()).then(|| cwd.trim().to_string()),
        model: (!model.trim().is_empty()).then(|| model.trim().to_string()),
        developer_instructions: delegated_instructions(policy),
        thread_id: thread_id.to_string(),
        ..Default::default()
    }
}

fn delegated_turn_params(
    thread_id: &str,
    prompt: &str,
    model: &str,
    policy: &CodexDelegatedPolicy,
) -> TurnStartParams {
    TurnStartParams {
        thread_id: thread_id.to_string(),
        input: vec![UserInput::Text {
            text: prompt.to_string(),
            text_elements: None,
        }],
        model: (!model.trim().is_empty()).then(|| model.trim().to_string()),
        sandbox_policy: Some(policy.sandbox_policy.clone()),
        approval_policy: Some(AskForApproval::Never),
        ..Default::default()
    }
}

static NEXT_DELEGATED_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct CodexDelegatedSession {
    id: String,
    thread_id: String,
    cwd: String,
    model: String,
    policy: CodexDelegatedPolicy,
    turn_id: tokio::sync::Mutex<Option<String>>,
    client: Arc<tokio::sync::Mutex<Option<AsyncClient>>>,
    timeout: Duration,
    /// Remaining turn budget for this session (one `run` = one app-server turn).
    max_turns: u32,
    runs: AtomicU32,
    aborted: AtomicBool,
}

#[async_trait]
impl AgentSession for CodexDelegatedSession {
    fn id(&self) -> &str {
        &self.id
    }

    async fn run(&self, prompt: &str) -> Result<SessionOutcome, AgentError> {
        if self.aborted.load(Ordering::SeqCst) {
            return Err(AgentError::Denied(
                "codex delegated session was aborted".to_string(),
            ));
        }
        let run_index = self.runs.fetch_add(1, Ordering::SeqCst);
        if run_index >= self.max_turns {
            self.runs.fetch_sub(1, Ordering::SeqCst);
            return Err(AgentError::Denied(format!(
                "codex session `{}` exhausted its turn budget ({} run(s) for max_turns {})",
                self.id, run_index, self.max_turns
            )));
        }

        let mut guard = self.client.lock().await;
        let client = guard
            .as_mut()
            .ok_or_else(|| AgentError::Denied("codex delegated session was aborted".to_string()))?;

        let turn = client
            .turn_start(&delegated_turn_params(
                &self.thread_id,
                prompt,
                &self.model,
                &self.policy,
            ))
            .await
            .map_err(map_codex_error)?;
        let turn_id = turn.turn.id;
        *self.turn_id.lock().await = Some(turn_id.clone());

        let deadline = Instant::now() + self.timeout;
        let mut text = String::new();
        let mut tool_events = Vec::new();
        let mut usage = None;

        loop {
            if self.aborted.load(Ordering::SeqCst) {
                let _ = client
                    .turn_interrupt(&TurnInterruptParams {
                        thread_id: self.thread_id.clone(),
                        turn_id: turn_id.clone(),
                    })
                    .await;
                return Err(AgentError::Denied(
                    "codex delegated session was aborted".to_string(),
                ));
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let _ = client
                    .turn_interrupt(&TurnInterruptParams {
                        thread_id: self.thread_id.clone(),
                        turn_id: turn_id.clone(),
                    })
                    .await;
                return Err(AgentError::Timeout(format!(
                    "codex turn `{turn_id}` did not finish within {:?}",
                    self.timeout
                )));
            }

            match tokio::time::timeout(remaining.min(Duration::from_secs(1)), client.next_message())
                .await
            {
                Err(_) => continue,
                Ok(Ok(Some(ServerMessage::Notification(notification)))) => match notification {
                    Notification::ItemCompleted(item) => {
                        let payload = item.item.payload;
                        if let ThreadItemPayload::AgentMessage { text: message, .. } = &payload {
                            text = message.clone();
                        } else if let Some(event) = codex_tool_event(&payload) {
                            tool_events.push(event);
                        }
                    }
                    Notification::ThreadTokenUsageUpdated(update) => {
                        usage = Some(UsageInfo {
                            requests: 1,
                            input_tokens: u64::try_from(update.token_usage.total.input_tokens)
                                .unwrap_or(0),
                            output_tokens: u64::try_from(update.token_usage.total.output_tokens)
                                .unwrap_or(0),
                            quota: String::new(),
                            detail: "codex thread token usage".to_string(),
                            ..UsageInfo::default()
                        });
                    }
                    Notification::TurnCompleted(completed) => {
                        return match completed.turn.status {
                            TurnStatus::Completed => Ok(SessionOutcome {
                                session_id: self.thread_id.clone(),
                                text,
                                turns: 1,
                                usage,
                                tool_events,
                            }),
                            TurnStatus::Interrupted => {
                                Err(AgentError::Denied("codex turn was interrupted".to_string()))
                            }
                            TurnStatus::Failed => Err(AgentError::Protocol(format!(
                                "codex turn failed: {}",
                                completed
                                    .turn
                                    .error
                                    .map(|error| error.message)
                                    .unwrap_or_else(|| "no error detail".to_string())
                            ))),
                            TurnStatus::InProgress => continue,
                        };
                    }
                    Notification::Error(error) => {
                        if error.will_retry {
                            tracing::warn!(
                                message = %error.error.message,
                                "codex reported a retryable error; waiting for the retry"
                            );
                        } else {
                            return Err(AgentError::Protocol(format!(
                                "codex error notification: {}",
                                error.error.message
                            )));
                        }
                    }
                    _ => {}
                },
                Ok(Ok(Some(ServerMessage::Request { id, request }))) => {
                    tracing::warn!(
                        method = request.method(),
                        "codex requested an approval during a delegated run; denying"
                    );
                    let _ = client
                        .respond_error(
                            id,
                            -32000,
                            "ibis delegated runs have no interactive approvals",
                        )
                        .await;
                }
                Ok(Ok(None)) => {
                    return Err(AgentError::Process(
                        "codex app-server closed before the turn completed".to_string(),
                    ));
                }
                Ok(Err(error)) => return Err(map_codex_error(error)),
            }
        }
    }

    async fn abort(&self) -> Result<(), AgentError> {
        self.aborted.store(true, Ordering::SeqCst);
        let turn_id = self.turn_id.lock().await.clone();
        let mut guard = self.client.lock().await;
        if let Some(client) = guard.as_mut() {
            if let Some(turn_id) = turn_id {
                let _ = client
                    .turn_interrupt(&TurnInterruptParams {
                        thread_id: self.thread_id.clone(),
                        turn_id,
                    })
                    .await;
            }
        }
        // A fork shares the app-server; only the last session shuts it down.
        if Arc::strong_count(&self.client) == 1 {
            if let Some(client) = guard.take() {
                let _ = client.shutdown().await;
            }
        }
        Ok(())
    }

    async fn fork(&self) -> Result<Box<dyn AgentSession>, AgentError> {
        let forked = {
            let mut guard = self.client.lock().await;
            let client = guard.as_mut().ok_or_else(|| {
                AgentError::Denied("codex delegated session was aborted".to_string())
            })?;
            client
                .thread_fork(&ThreadForkParams {
                    thread_id: self.thread_id.clone(),
                    cwd: (!self.cwd.is_empty()).then(|| self.cwd.clone()),
                    model: (!self.model.trim().is_empty()).then(|| self.model.clone()),
                    sandbox: Some(self.policy.sandbox.clone()),
                    approval_policy: Some(AskForApproval::Never),
                    ephemeral: Some(false),
                    ..Default::default()
                })
                .await
                .map_err(map_codex_error)?
        };
        Ok(Box::new(Self {
            id: format!(
                "codex-fork-{}-{}",
                std::process::id(),
                NEXT_DELEGATED_SESSION.fetch_add(1, Ordering::Relaxed)
            ),
            thread_id: forked.thread.id,
            cwd: self.cwd.clone(),
            model: self.model.clone(),
            policy: self.policy.clone(),
            turn_id: tokio::sync::Mutex::new(None),
            client: Arc::clone(&self.client),
            timeout: self.timeout,
            max_turns: self.max_turns,
            runs: AtomicU32::new(0),
            aborted: AtomicBool::new(false),
        }))
    }
}

/// One executed codex item as a `tool_events` summary. `None` for non-tool
/// items and for declined actions (nothing ran).
fn codex_tool_event(payload: &ThreadItemPayload) -> Option<String> {
    match payload {
        ThreadItemPayload::CommandExecution {
            command,
            status: CommandExecutionStatus::Completed | CommandExecutionStatus::Failed,
            ..
        } => Some(format!("bash({})", process::truncate(command, 120))),
        ThreadItemPayload::FileChange {
            changes,
            status: PatchApplyStatus::Completed | PatchApplyStatus::Failed,
            ..
        } => Some(format!("file_change({} files)", changes.len())),
        ThreadItemPayload::McpToolCall {
            server,
            tool,
            status: McpToolCallStatus::Completed | McpToolCallStatus::Failed,
            ..
        } => Some(format!("mcp:{server}:{tool}")),
        ThreadItemPayload::WebSearch { query, .. } => {
            Some(format!("web_search({})", process::truncate(query, 120)))
        }
        ThreadItemPayload::DynamicToolCall { tool, status, .. } => {
            Some(format!("dynamic_tool:{tool} ({status:?})"))
        }
        ThreadItemPayload::CollabAgentToolCall { .. } => Some("collab_agent_tool_call".to_string()),
        _ => None,
    }
}

fn map_codex_error(error: codex_codes::Error) -> AgentError {
    match error {
        codex_codes::Error::BinaryNotFound { name } => AgentError::NotFound(format!(
            "codex binary `{name}` not found; install the Codex CLI or set a valid binary path"
        )),
        codex_codes::Error::Io(error) => AgentError::Io(format!("codex I/O: {error}")),
        codex_codes::Error::ProcessFailed(code, message) => {
            AgentError::Process(format!("codex exited with {code}: {message}"))
        }
        codex_codes::Error::ConnectionClosed | codex_codes::Error::ServerClosed => {
            AgentError::Process("codex app-server closed".to_string())
        }
        codex_codes::Error::Protocol(message) => {
            AgentError::Protocol(format!("codex protocol: {message}"))
        }
        codex_codes::Error::Deserialization(error) => {
            AgentError::Protocol(format!("codex decode: {error}"))
        }
        codex_codes::Error::Json(error) => AgentError::Protocol(format!("codex JSON: {error}")),
        other => AgentError::Process(format!("codex: {other}")),
    }
}

async fn drive_login(binary: String, shared: Arc<LoginShared>) {
    let mut client = match AsyncClient::start_with(AppServerBuilder::new().command(binary)).await {
        Ok(client) => client,
        Err(error) => {
            shared.fail(format!("codex app-server failed to start: {error}"));
            return;
        }
    };

    let login = match client
        .account_login_start(&LoginAccountParams::ChatgptDeviceCode)
        .await
    {
        Ok(response) => response,
        Err(device_error) => {
            // Older CLIs may not support the device-code grant; fall back to
            // the browser URL flow before giving up.
            match client
                .account_login_start(&LoginAccountParams::Chatgpt {
                    app_brand: None,
                    codex_streamlined_login: None,
                    use_hosted_login_success_page: None,
                })
                .await
            {
                Ok(response) => response,
                Err(browser_error) => {
                    shared.fail(format!(
                        "codex login could not start (device code: {device_error}; \
                         browser: {browser_error})"
                    ));
                    let _ = client.shutdown().await;
                    return;
                }
            }
        }
    };

    let login_id = match login {
        LoginAccountResponse::ChatgptDeviceCode {
            login_id,
            user_code,
            verification_url,
        } => {
            shared.set_code_required(true);
            shared.set_awaiting(
                verification_url,
                user_code,
                "Open the URL and approve the device code in your browser.",
            );
            login_id
        }
        LoginAccountResponse::Chatgpt { auth_url, login_id } => {
            shared.set_code_required(false);
            shared.set_awaiting(
                auth_url,
                "",
                "Open the URL and approve the login in your browser.",
            );
            login_id
        }
        LoginAccountResponse::ApiKey
        | LoginAccountResponse::ChatgptAuthTokens
        | LoginAccountResponse::AmazonBedrock => {
            shared.set_code_required(false);
            shared.complete("codex login completed without user interaction");
            let _ = client.shutdown().await;
            return;
        }
    };

    loop {
        if shared.is_cancelled() {
            let _ = client
                .account_login_cancel(&CancelLoginAccountParams {
                    login_id: login_id.clone(),
                })
                .await;
            let _ = client.shutdown().await;
            shared.cancelled_status();
            return;
        }

        let slice = shared.remaining().min(Duration::from_secs(1));
        if slice.is_zero() {
            shared.fail("login timed out after 10 minutes");
            let _ = client.shutdown().await;
            return;
        }

        match tokio::time::timeout(slice, client.next_message()).await {
            Err(_) => continue,
            Ok(Ok(Some(ServerMessage::Notification(Notification::AccountLoginCompleted(
                completed,
            ))))) => {
                if completed.success {
                    shared.complete("login complete");
                } else {
                    shared.fail(
                        completed
                            .error
                            .unwrap_or_else(|| "codex login failed".to_string()),
                    );
                }
                let _ = client.shutdown().await;
                return;
            }
            Ok(Ok(Some(_))) => continue,
            Ok(Ok(None)) => {
                shared.fail("codex app-server closed before the login completed");
                return;
            }
            Ok(Err(error)) => {
                shared.fail(format!("codex login stream failed: {error}"));
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_thread_params_pin_read_only_and_no_approvals() {
        let params = reasoning_thread_params("/tmp/work", "gpt-5.4-codex", "SYSTEM");
        let value = serde_json::to_value(&params).expect("serialize");
        assert_eq!(value["approvalPolicy"], "never");
        assert_eq!(value["sandbox"], "read-only");
        assert_eq!(value["ephemeral"], true);
        assert_eq!(value["cwd"], "/tmp/work");
        assert_eq!(value["model"], "gpt-5.4-codex");
        assert_eq!(value["baseInstructions"], "SYSTEM");
    }

    #[test]
    fn reasoning_turn_params_pin_read_only_sandbox_without_network() {
        let params = reasoning_turn_params("thread-1", "hello");
        let value = serde_json::to_value(&params).expect("serialize");
        assert_eq!(value["threadId"], "thread-1");
        assert_eq!(value["approvalPolicy"], "never");
        assert_eq!(value["sandboxPolicy"]["type"], "readOnly");
        assert_eq!(value["sandboxPolicy"]["networkAccess"], false);
        assert_eq!(value["input"][0]["type"], "text");
        assert_eq!(value["input"][0]["text"], "hello");
    }

    #[test]
    fn empty_optional_fields_are_omitted() {
        let params = reasoning_thread_params("", "", "");
        let value = serde_json::to_value(&params).expect("serialize");
        assert!(value.get("cwd").is_none());
        assert!(value.get("model").is_none());
        assert!(value.get("baseInstructions").is_none());
    }

    #[test]
    fn delegated_deny_all_and_read_only_pin_the_read_only_sandbox() {
        for permission in [Permission::DenyAll, Permission::ReadOnly, Permission::Ask] {
            let policy = CodexDelegatedPolicy::for_permission(permission);
            assert_eq!(policy.sandbox, SandboxMode::Read_only, "{permission:?}");
            let value = serde_json::to_value(&policy.sandbox_policy).expect("serialize");
            assert_eq!(value["type"], "readOnly");
            assert_eq!(value["networkAccess"], false);
            if permission == Permission::Ask {
                assert_eq!(policy.permission, Permission::ReadOnly);
            }
        }
    }

    #[test]
    fn delegated_allow_uses_workspace_write_never_full_access() {
        let policy = CodexDelegatedPolicy::for_permission(Permission::Allow);
        assert_eq!(policy.sandbox, SandboxMode::Workspace_write);
        let value = serde_json::to_value(&policy.sandbox_policy).expect("serialize");
        assert_eq!(value["type"], "workspaceWrite");
        assert_eq!(value["networkAccess"], true);
        assert!(!serde_json::to_string(&policy.sandbox_policy)
            .expect("serialize")
            .contains("dangerFullAccess"));
    }

    #[test]
    fn delegated_thread_params_are_persisted_and_never_approved() {
        let policy = CodexDelegatedPolicy::for_permission(Permission::ReadOnly);
        let params = delegated_thread_params("/tmp/work", "gpt-5.4-codex", &policy);
        let value = serde_json::to_value(&params).expect("serialize");
        assert_eq!(value["approvalPolicy"], "never");
        assert_eq!(value["sandbox"], "read-only");
        assert_eq!(
            value["ephemeral"], false,
            "the checkpoint must be resumable"
        );
        assert_eq!(value["cwd"], "/tmp/work");
        assert_eq!(value["model"], "gpt-5.4-codex");
    }

    #[test]
    fn delegated_resume_params_carry_the_thread_and_policy() {
        let policy = CodexDelegatedPolicy::for_permission(Permission::Allow);
        let params = delegated_resume_params("thread-9", "/tmp/work", "", &policy);
        let value = serde_json::to_value(&params).expect("serialize");
        assert_eq!(value["threadId"], "thread-9");
        assert_eq!(value["approvalPolicy"], "never");
        assert_eq!(value["sandbox"], "workspace-write");
        assert!(value.get("model").is_none());
    }

    #[test]
    fn delegated_turn_params_use_the_policy_sandbox() {
        let policy = CodexDelegatedPolicy::for_permission(Permission::Allow);
        let params = delegated_turn_params("thread-1", "do it", "gpt-5.4-codex", &policy);
        let value = serde_json::to_value(&params).expect("serialize");
        assert_eq!(value["threadId"], "thread-1");
        assert_eq!(value["approvalPolicy"], "never");
        assert_eq!(value["sandboxPolicy"]["type"], "workspaceWrite");
        assert_eq!(value["model"], "gpt-5.4-codex");
    }
}

#[cfg(test)]
mod delegated_outcome_tests {
    use super::*;

    fn payload(value: serde_json::Value) -> ThreadItemPayload {
        serde_json::from_value(value).expect("payload fixture")
    }

    #[test]
    fn executed_commands_and_changes_become_tool_events() {
        let command = payload(serde_json::json!({
            "type": "commandExecution", "id": "c1", "command": "echo HI",
            "commandActions": [], "cwd": "/tmp", "status": "completed"
        }));
        assert_eq!(codex_tool_event(&command).as_deref(), Some("bash(echo HI)"));

        let change = payload(serde_json::json!({
            "type": "fileChange", "id": "f1", "status": "completed",
            "changes": [{ "path": "a.txt", "kind": { "type": "update" }, "diff": "" }]
        }));
        assert_eq!(
            codex_tool_event(&change).as_deref(),
            Some("file_change(1 files)")
        );

        let mcp = payload(serde_json::json!({
            "type": "mcpToolCall", "id": "m1", "server": "srv", "tool": "search",
            "arguments": {}, "status": "completed"
        }));
        assert_eq!(codex_tool_event(&mcp).as_deref(), Some("mcp:srv:search"));

        let search = payload(serde_json::json!({
            "type": "webSearch", "id": "w1", "query": "rust"
        }));
        assert_eq!(
            codex_tool_event(&search).as_deref(),
            Some("web_search(rust)")
        );
    }

    #[test]
    fn declined_commands_and_messages_are_not_tool_events() {
        let declined = payload(serde_json::json!({
            "type": "commandExecution", "id": "c1", "command": "rm -rf /",
            "commandActions": [], "cwd": "/tmp", "status": "declined"
        }));
        assert!(codex_tool_event(&declined).is_none());

        let message = payload(serde_json::json!({
            "type": "agentMessage", "id": "m1", "text": "the answer"
        }));
        assert!(codex_tool_event(&message).is_none());
    }

    #[test]
    fn deny_all_adds_a_no_tools_instruction() {
        let deny = CodexDelegatedPolicy::for_permission(Permission::DenyAll);
        assert!(delegated_instructions(&deny)
            .expect("instruction")
            .contains("must not use any tools"));
        let read_only = CodexDelegatedPolicy::for_permission(Permission::ReadOnly);
        assert!(delegated_instructions(&read_only).is_none());
        let allow = CodexDelegatedPolicy::for_permission(Permission::Allow);
        assert!(delegated_instructions(&allow).is_none());
    }
}
