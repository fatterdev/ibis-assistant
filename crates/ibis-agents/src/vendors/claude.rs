//! Claude Code adapter (`claude-codes`).
//!
//! # Reasoning constraints
//!
//! `claude-codes` always launches the CLI with `--print` (one query, then
//! exit), so a reasoning call is a single turn by construction. On top of that
//! the adapter sets:
//!
//! - `--permission-mode dontAsk` — no interactive permission prompt can hang
//!   a headless call; anything that would need approval is denied.
//! - `--disallowed-tools <every built-in>` — even tools that are allowed by
//!   default (read/glob/grep) are removed.
//! - `--strict-mcp-config --mcp-config '{"mcpServers":{}}'` — the user's MCP
//!   servers are not loaded, so MCP tools cannot run.
//! - `--append-system-prompt <profile prompt>` — the profile's instructions
//!   ride along with the CLI's built-in prompt.
//!
//! The adapter also scans every assistant content block and reports any
//! `tool_use`/`mcp_tool_use`/`server_tool_use` block as an executed tool; the
//! reasoning provider turns that into a hard error under a deny-all profile.
//! Live verification requires a machine with Claude Code installed and
//! authenticated.
//!
//! # Delegated constraints (S6)
//!
//! - `deny_all`: `dontAsk` + every built-in disallowed + an empty strict MCP
//!   config.
//! - `read_only` / `ask`: `dontAsk` + every write/execute/web tool disallowed;
//!   `Read`, `Glob`, `Grep` stay available. (`WebFetch`/`WebSearch` are denied
//!   because the server's post-turn audit classifies them as writes.)
//! - `allow`: `bypassPermissions` + `--dangerously-skip-permissions`; the
//!   user's MCP servers are loaded.
//! - `claude-codes` 2.1.323 exposes no `--max-turns` builder method; the CLI
//!   runs its own loop and the server enforces the turn budget from
//!   `ResultMessage.num_turns` on the next pass.
//! - `SessionRequest.sandbox` is informational (no container).
//! - `fork_from` maps to `--resume <id> --fork-session`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use claude_codes::auth::{auth_status_with_binary, LoginFlow as ClaudeLoginFlow, LoginMode};
use claude_codes::models::ClaudeModel;
use claude_codes::{
    AsyncClient, ClaudeCliBuilder, ClaudeOutput, ContentBlock, Error as ClaudeError, PermissionMode,
};

use crate::login::{LoginCommand, LoginShared, LoginSlot};
use crate::process;
use crate::session;
use crate::{
    AgentBackend, AgentError, AgentSession, AgentVendor, AuthStatus, BackendSettings, Detection,
    HealthReport, LoginFlow, ModelInfo, Permission, SessionOutcome, SessionRequest, UsageInfo,
};

/// Every documented Claude Code built-in tool. Unknown future tools are still
/// denied by `dontAsk` (anything not explicitly allowed cannot run headless).
const CLAUDE_BUILTIN_TOOLS: [&str; 18] = [
    "Task",
    "Bash",
    "BashOutput",
    "KillShell",
    "Glob",
    "Grep",
    "Read",
    "Edit",
    "MultiEdit",
    "Write",
    "NotebookEdit",
    "WebFetch",
    "WebSearch",
    "TodoWrite",
    "ExitPlanMode",
    "Skill",
    "SlashCommand",
    "AskUserQuestion",
];

/// An empty MCP configuration: no user MCP server is loaded for reasoning.
const EMPTY_MCP_CONFIG: &str = r#"{"mcpServers":{}}"#;

pub(crate) struct ClaudeBackend {
    settings: BackendSettings,
    login: LoginSlot,
}

impl ClaudeBackend {
    pub(crate) fn new(settings: BackendSettings) -> Self {
        Self {
            settings,
            login: LoginSlot::new(),
        }
    }
}

#[async_trait]
impl AgentBackend for ClaudeBackend {
    fn vendor(&self) -> AgentVendor {
        AgentVendor::Claude
    }

    fn settings(&self) -> &BackendSettings {
        &self.settings
    }

    async fn detect(&self) -> Detection {
        process::detect_vendor(AgentVendor::Claude, &self.settings.binary).await
    }

    async fn auth_status(&self) -> AuthStatus {
        let binary = self.settings.binary.clone();
        if let Err(error) = process::find_binary(&binary) {
            return AuthStatus {
                exposed: true,
                detail: error.to_string(),
                ..AuthStatus::default()
            };
        }

        let task = tokio::task::spawn_blocking(move || auth_status_with_binary(&binary));
        match tokio::time::timeout(Duration::from_secs(5), task).await {
            Ok(Ok(Ok(status))) => {
                let identity = status
                    .email
                    .or(status.org_name)
                    .or(status.auth_method)
                    .unwrap_or_default();
                let plan = status.subscription_type.unwrap_or_default();
                let detail = match status.api_provider {
                    Some(provider) => {
                        format!("claude auth status via claude-codes (provider {provider})")
                    }
                    None => "claude auth status via claude-codes".to_string(),
                };
                AuthStatus {
                    exposed: true,
                    authenticated: status.logged_in,
                    identity,
                    plan,
                    detail,
                }
            }
            Ok(Ok(Err(error))) => AuthStatus {
                exposed: true,
                detail: format!("claude-codes auth status failed: {error}"),
                ..AuthStatus::default()
            },
            Ok(Err(error)) => AuthStatus {
                exposed: true,
                detail: format!("claude auth status task failed: {error}"),
                ..AuthStatus::default()
            },
            Err(_) => AuthStatus {
                exposed: true,
                detail: "claude auth status timed out after 5 s".to_string(),
                ..AuthStatus::default()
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
        Ok(ClaudeModel::known()
            .iter()
            .map(|model| ModelInfo {
                id: model.cli_arg().to_string(),
                label: model.display_name().to_string(),
            })
            .collect())
    }

    /// Claude exposes the subscription plan but no account-level usage totals.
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

/// Build the S5 reasoning session with the strict Claude CLI profile.
pub(crate) async fn start_reasoning_session(
    backend: &dyn AgentBackend,
    req: SessionRequest,
) -> Result<Box<dyn AgentSession>, AgentError> {
    let settings = backend.settings();
    let binary = process::resolve_binary(AgentVendor::Claude, &settings.binary)?;
    let builder = reasoning_builder(binary, &req);

    let client = AsyncClient::from_builder(builder)
        .await
        .map_err(map_claude_error)?;

    Ok(Box::new(ClaudeReasoningSession {
        id: format!(
            "claude-reasoning-{}-{}",
            std::process::id(),
            NEXT_REASONING_SESSION.fetch_add(1, Ordering::Relaxed)
        ),
        client: tokio::sync::Mutex::new(Some(client)),
        timeout: Duration::from_secs(req.timeout_secs.max(1)),
        aborted: AtomicBool::new(false),
    }))
}

/// Build the strict Claude CLI profile. Kept separate so a unit test can
/// inspect the exact argument list without spawning the CLI.
fn reasoning_builder(binary: std::path::PathBuf, req: &SessionRequest) -> ClaudeCliBuilder {
    let mut builder = ClaudeCliBuilder::new()
        .command(binary)
        .permission_mode(PermissionMode::DontAsk)
        .disallowed_tools(CLAUDE_BUILTIN_TOOLS)
        .strict_mcp_config(true)
        .mcp_config([EMPTY_MCP_CONFIG]);
    if !req.cwd.trim().is_empty() {
        builder = builder.working_directory(req.cwd.trim());
    }
    if !req.model.trim().is_empty() {
        builder = builder.model(req.model.trim());
    }
    if !req.prompt.trim().is_empty() {
        builder = builder.append_system_prompt(req.prompt.clone());
    }
    builder
}

static NEXT_REASONING_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct ClaudeReasoningSession {
    id: String,
    client: tokio::sync::Mutex<Option<AsyncClient>>,
    timeout: Duration,
    aborted: AtomicBool,
}

#[async_trait]
impl AgentSession for ClaudeReasoningSession {
    fn id(&self) -> &str {
        &self.id
    }

    async fn run(&self, prompt: &str) -> Result<SessionOutcome, AgentError> {
        if self.aborted.load(Ordering::SeqCst) {
            return Err(AgentError::Denied(
                "claude reasoning session was aborted".to_string(),
            ));
        }

        let outputs = {
            let mut guard = self.client.lock().await;
            let client = guard.as_mut().ok_or_else(|| {
                AgentError::Denied("claude reasoning session was aborted".to_string())
            })?;
            let future = client.query(prompt);
            match tokio::time::timeout(self.timeout, future).await {
                Ok(result) => result.map_err(map_claude_error)?,
                Err(_) => {
                    let _ = client.interrupt().await;
                    return Err(AgentError::Timeout(format!(
                        "claude session `{}` did not finish within {:?}",
                        self.id, self.timeout
                    )));
                }
            }
        };

        build_outcome(&self.id, outputs)
    }

    async fn abort(&self) -> Result<(), AgentError> {
        self.aborted.store(true, Ordering::SeqCst);
        let mut guard = self.client.lock().await;
        if let Some(mut client) = guard.take() {
            let _ = client.interrupt().await;
            let _ = client.shutdown().await;
        }
        Ok(())
    }

    async fn fork(&self) -> Result<Box<dyn AgentSession>, AgentError> {
        Err(AgentError::Unsupported(
            "claude reasoning sessions are single-use; delegated-run forks land in S6".to_string(),
        ))
    }
}

/// Claude tools a `read_only` delegated session keeps enabled.
const CLAUDE_READ_TOOLS: [&str; 3] = ["Read", "Glob", "Grep"];

/// Claude built-ins a `read_only` delegated session disallows: everything
/// except [`CLAUDE_READ_TOOLS`]. `WebFetch`/`WebSearch` are read-only on the
/// wire but the server's post-turn audit classifies them as writes, so they
/// are denied until that classifier is extended.
const CLAUDE_WRITE_TOOLS: [&str; 15] = [
    "Task",
    "Bash",
    "BashOutput",
    "KillShell",
    "Edit",
    "MultiEdit",
    "Write",
    "NotebookEdit",
    "WebFetch",
    "WebSearch",
    "TodoWrite",
    "ExitPlanMode",
    "Skill",
    "SlashCommand",
    "AskUserQuestion",
];

/// Delegated (S6) policy: the Claude CLI permission mode, the disallowed tool
/// list, and whether the user's MCP servers are loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ClaudeDelegatedPolicy {
    /// Effective policy (an `ask` turn-level approval runs as `read_only`).
    permission: Permission,
    mode: PermissionMode,
    disallowed: Vec<&'static str>,
    strict_mcp: bool,
}

impl ClaudeDelegatedPolicy {
    fn for_permission(permission: Permission) -> Self {
        debug_assert!(
            CLAUDE_READ_TOOLS
                .iter()
                .all(|tool| !CLAUDE_WRITE_TOOLS.contains(tool)),
            "the read and write tool lists must be disjoint"
        );
        match permission {
            Permission::DenyAll => Self {
                permission,
                mode: PermissionMode::DontAsk,
                disallowed: CLAUDE_BUILTIN_TOOLS.to_vec(),
                strict_mcp: true,
            },
            // `ask` is approved by the server before the session starts; the
            // session itself runs read-only. Per-tool parking needs an
            // `AgentSession` callback the frozen trait does not expose.
            Permission::ReadOnly | Permission::Ask => Self {
                permission: Permission::ReadOnly,
                mode: PermissionMode::DontAsk,
                disallowed: CLAUDE_WRITE_TOOLS.to_vec(),
                strict_mcp: true,
            },
            // No gate. `BypassPermissions` is the SDK's equivalent of
            // `--dangerously-skip-permissions`; `acceptEdits` still prompts
            // for Bash, which cannot be answered in a headless run.
            Permission::Allow => Self {
                permission,
                mode: PermissionMode::BypassPermissions,
                disallowed: Vec::new(),
                strict_mcp: false,
            },
        }
    }
}

/// Build the S6 delegated session: the full `--print` agent loop under the
/// requested policy.
///
/// `claude-codes` 2.1.323 does not expose a `--max-turns` builder method; the
/// CLI's own loop runs to its `Result` message and the server enforces the
/// turn budget from `ResultMessage.num_turns` on the next pass.
pub(crate) async fn start_delegated_session(
    backend: &dyn AgentBackend,
    req: SessionRequest,
) -> Result<Box<dyn AgentSession>, AgentError> {
    let settings = backend.settings();
    let binary = process::resolve_binary(AgentVendor::Claude, &settings.binary)?;
    let policy = ClaudeDelegatedPolicy::for_permission(req.permission);
    let fork_from = req
        .fork_from
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let builder = delegated_builder(binary.clone(), &req.cwd, &req.model, &policy, fork_from);
    let client = AsyncClient::from_builder(builder)
        .await
        .map_err(map_claude_error)?;

    Ok(Box::new(ClaudeDelegatedSession {
        id: format!(
            "claude-delegated-{}-{}",
            std::process::id(),
            NEXT_DELEGATED_SESSION.fetch_add(1, Ordering::Relaxed)
        ),
        binary,
        cwd: req.cwd.clone(),
        model: req.model.clone(),
        policy,
        client: Arc::new(tokio::sync::Mutex::new(Some(client))),
        vendor_session_id: Arc::new(tokio::sync::Mutex::new(None)),
        timeout: Duration::from_secs(req.timeout_secs.max(1)),
        aborted: AtomicBool::new(false),
    }))
}

fn delegated_builder(
    binary: PathBuf,
    cwd: &str,
    model: &str,
    policy: &ClaudeDelegatedPolicy,
    fork_from: Option<&str>,
) -> ClaudeCliBuilder {
    let mut builder = ClaudeCliBuilder::new()
        .command(binary)
        .permission_mode(policy.mode);
    if policy.mode == PermissionMode::BypassPermissions {
        // `allow` means no gate: both the mode and the explicit bypass flag,
        // so a headless run never waits for an approval prompt.
        builder = builder.dangerously_skip_permissions(true);
    }
    if !policy.disallowed.is_empty() {
        builder = builder.disallowed_tools(policy.disallowed.clone());
    }
    if policy.strict_mcp {
        builder = builder
            .strict_mcp_config(true)
            .mcp_config([EMPTY_MCP_CONFIG]);
    }
    if !cwd.trim().is_empty() {
        builder = builder.working_directory(cwd.trim());
    }
    if !model.trim().is_empty() {
        builder = builder.model(model.trim());
    }
    if let Some(source) = fork_from {
        builder = builder.fork_from(source);
    }
    builder
}

static NEXT_DELEGATED_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct ClaudeDelegatedSession {
    id: String,
    binary: PathBuf,
    cwd: String,
    model: String,
    policy: ClaudeDelegatedPolicy,
    client: Arc<tokio::sync::Mutex<Option<AsyncClient>>>,
    /// The CLI's session UUID, learned from the first `Result` message.
    vendor_session_id: Arc<tokio::sync::Mutex<Option<String>>>,
    timeout: Duration,
    aborted: AtomicBool,
}

#[async_trait]
impl AgentSession for ClaudeDelegatedSession {
    fn id(&self) -> &str {
        &self.id
    }

    async fn run(&self, prompt: &str) -> Result<SessionOutcome, AgentError> {
        if self.aborted.load(Ordering::SeqCst) {
            return Err(AgentError::Denied(
                "claude delegated session was aborted".to_string(),
            ));
        }

        let outputs = {
            let mut guard = self.client.lock().await;
            let client = guard.as_mut().ok_or_else(|| {
                AgentError::Denied("claude delegated session was aborted".to_string())
            })?;
            let future = client.query(prompt);
            match tokio::time::timeout(self.timeout, future).await {
                Ok(result) => result.map_err(map_claude_error)?,
                Err(_) => {
                    let _ = client.interrupt().await;
                    return Err(AgentError::Timeout(format!(
                        "claude session `{}` did not finish within {:?}",
                        self.id, self.timeout
                    )));
                }
            }
        };

        let outcome = build_outcome(&self.id, outputs)?;
        if !outcome.session_id.trim().is_empty() {
            *self.vendor_session_id.lock().await = Some(outcome.session_id.clone());
        }
        Ok(outcome)
    }

    async fn abort(&self) -> Result<(), AgentError> {
        self.aborted.store(true, Ordering::SeqCst);
        let mut guard = self.client.lock().await;
        if let Some(mut client) = guard.take() {
            let _ = client.interrupt().await;
            let _ = client.shutdown().await;
        }
        Ok(())
    }

    async fn fork(&self) -> Result<Box<dyn AgentSession>, AgentError> {
        let source = self
            .vendor_session_id
            .lock()
            .await
            .clone()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                AgentError::Unsupported(format!(
                    "claude session `{}` has no vendor session id yet; run at least one turn \
                     before forking",
                    self.id
                ))
            })?;
        let builder = delegated_builder(
            self.binary.clone(),
            &self.cwd,
            &self.model,
            &self.policy,
            Some(&source),
        );
        let client = AsyncClient::from_builder(builder)
            .await
            .map_err(map_claude_error)?;
        Ok(Box::new(Self {
            id: format!(
                "claude-fork-{}-{}",
                std::process::id(),
                NEXT_DELEGATED_SESSION.fetch_add(1, Ordering::Relaxed)
            ),
            binary: self.binary.clone(),
            cwd: self.cwd.clone(),
            model: self.model.clone(),
            policy: self.policy.clone(),
            client: Arc::new(tokio::sync::Mutex::new(Some(client))),
            vendor_session_id: Arc::new(tokio::sync::Mutex::new(None)),
            timeout: self.timeout,
            aborted: AtomicBool::new(false),
        }))
    }
}

fn build_outcome(
    session_id: &str,
    outputs: Vec<ClaudeOutput>,
) -> Result<SessionOutcome, AgentError> {
    let mut vendor_session_id = session_id.to_string();
    let mut text = String::new();
    let mut tool_events = Vec::new();
    let mut turns = 0u32;
    let mut usage: Option<UsageInfo> = None;
    let mut failure: Option<String> = None;

    for output in outputs {
        match output {
            ClaudeOutput::Assistant(message) => {
                let mut message_text = String::new();
                for block in message.message.content {
                    match block {
                        ContentBlock::Text(block) => message_text.push_str(&block.text),
                        ContentBlock::ToolUse(block) => tool_events.push(format!(
                            "{}({})",
                            block.name,
                            process::truncate(&block.input.to_string(), 120)
                        )),
                        ContentBlock::McpToolUse(block) => tool_events.push(format!(
                            "mcp:{}:{}",
                            block.server_name.unwrap_or_default(),
                            block.name
                        )),
                        ContentBlock::ServerToolUse(block) => {
                            tool_events.push(format!("server:{}", block.name));
                        }
                        ContentBlock::WebSearchToolResult(_)
                        | ContentBlock::CodeExecutionToolResult(_) => {
                            tool_events.push("server_tool_result".to_string());
                        }
                        _ => {}
                    }
                }
                // Later assistant messages are the model's later steps; the
                // last one with text is the answer.
                if !message_text.trim().is_empty() {
                    text = message_text;
                }
            }
            ClaudeOutput::Result(result) => {
                if !result.session_id.trim().is_empty() {
                    vendor_session_id = result.session_id.clone();
                }
                turns = u32::try_from(result.num_turns).unwrap_or(0).max(1);
                usage = result.usage.map(|usage| UsageInfo {
                    requests: u64::from(turns),
                    input_tokens: u64::from(usage.input_tokens)
                        + u64::from(usage.cache_creation_input_tokens)
                        + u64::from(usage.cache_read_input_tokens),
                    output_tokens: u64::from(usage.output_tokens),
                    quota: String::new(),
                    detail: format!("claude cost ${:.6}", result.total_cost_usd),
                    ..UsageInfo::default()
                });
                let result_text = result.result;
                if text.trim().is_empty() {
                    if let Some(result_text) = result_text.clone() {
                        text = result_text;
                    }
                }
                if result.is_error {
                    failure =
                        Some(result_text.unwrap_or_else(|| "claude query failed".to_string()));
                }
            }
            ClaudeOutput::Error(error) => {
                failure = Some(format!("claude API error: {error:?}"));
            }
            _ => {}
        }
    }

    if let Some(message) = failure {
        return Err(AgentError::Protocol(message));
    }

    Ok(SessionOutcome {
        session_id: vendor_session_id,
        text,
        turns: turns.max(1),
        usage,
        tool_events,
    })
}

fn map_claude_error(error: ClaudeError) -> AgentError {
    match error {
        ClaudeError::BinaryNotFound { name } => AgentError::NotFound(format!(
            "claude binary `{name}` not found; install Claude Code or set a valid binary path"
        )),
        ClaudeError::Timeout => AgentError::Timeout("claude CLI timed out".to_string()),
        ClaudeError::Io(error) => AgentError::Io(format!("claude I/O: {error}")),
        ClaudeError::Protocol(message) => {
            AgentError::Protocol(format!("claude protocol: {message}"))
        }
        ClaudeError::InvalidMessageType(message) => {
            AgentError::Protocol(format!("claude message type: {message}"))
        }
        ClaudeError::MissingField(message) => {
            AgentError::Protocol(format!("claude missing field: {message}"))
        }
        ClaudeError::InvalidState(message) => {
            AgentError::Protocol(format!("claude state: {message}"))
        }
        ClaudeError::ConnectionClosed => {
            AgentError::Process("claude CLI closed the connection".to_string())
        }
        ClaudeError::Deserialization(error) => {
            AgentError::Protocol(format!("claude decode: {error}"))
        }
        ClaudeError::SessionNotInitialized => {
            AgentError::Process("claude session was not initialized".to_string())
        }
        ClaudeError::Json(error) => AgentError::Protocol(format!("claude JSON: {error}")),
        other => AgentError::Process(format!("claude: {other}")),
    }
}

/// The Claude login API is blocking (PTY-driven), so the driver runs on a
/// blocking thread and checks cancellation between bounded waits.
async fn drive_login(binary: String, shared: Arc<LoginShared>) {
    let panic_shared = Arc::clone(&shared);
    if tokio::task::spawn_blocking(move || drive_login_blocking(binary, shared))
        .await
        .is_err()
    {
        panic_shared.fail("claude login driver panicked");
    }
}

fn drive_login_blocking(binary: String, shared: Arc<LoginShared>) {
    let mut flow = match ClaudeLoginFlow::start_with_binary(&binary, LoginMode::ClaudeAi) {
        Ok(flow) => flow,
        Err(error) => {
            shared.fail(format!("claude login could not start: {error}"));
            return;
        }
    };
    shared.set_code_required(true);
    shared.set_accepts_code(true);

    let mut url: Option<String> = None;
    while url.is_none() {
        if shared.is_cancelled() {
            shared.cancelled_status();
            return;
        }
        if shared.remaining().is_zero() {
            shared.fail("login timed out after 10 minutes");
            return;
        }
        match flow.auth_url(Duration::from_secs(1)) {
            Ok(found) => url = Some(found),
            Err(ClaudeError::Timeout) => continue,
            Err(error) => {
                shared.fail(format!(
                    "claude login could not obtain the authorization URL: {error}"
                ));
                return;
            }
        }
    }

    shared.set_awaiting(
        url.unwrap_or_default(),
        "",
        "Open the URL, sign in, and paste the authorization code.",
    );

    let mut commands = shared.take_commands();

    loop {
        if shared.is_cancelled() {
            shared.cancelled_status();
            return;
        }
        if shared.remaining().is_zero() {
            shared.fail("login timed out after 10 minutes");
            return;
        }

        match flow.poll_outcome(Duration::from_millis(250)) {
            Ok(Some(_)) => {
                shared.complete("login complete");
                return;
            }
            Ok(None) => {}
            Err(error) => {
                shared.fail(format!("claude login failed: {error}"));
                return;
            }
        }

        while let Some(command) = commands
            .as_mut()
            .and_then(|receiver| receiver.try_recv().ok())
        {
            match command {
                LoginCommand::SubmitCode(code) => {
                    match flow.submit_code_and_wait(&code, Duration::from_secs(2)) {
                        Ok(_) => {
                            shared.complete("login complete");
                            return;
                        }
                        Err(ClaudeError::CodeRejected { message }) => {
                            match flow.retry_new_url(Duration::from_secs(2)) {
                                Ok(new_url) => shared.set_awaiting(
                                    new_url,
                                    "",
                                    format!(
                                        "code rejected: {message}; authorize again at the new URL"
                                    ),
                                ),
                                Err(error) => {
                                    shared.fail(format!(
                                        "code rejected ({message}) and the retry URL could not be \
                                         obtained: {error}"
                                    ));
                                    return;
                                }
                            }
                        }
                        Err(ClaudeError::LoginTimeout { .. }) => {
                            shared.set_message(
                                "code submitted; waiting for the CLI to confirm the login",
                            );
                        }
                        Err(error) => {
                            shared.fail(format!("claude login failed: {error}"));
                            return;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reasoning_request() -> SessionRequest {
        SessionRequest {
            cwd: std::env::temp_dir().display().to_string(),
            prompt: "SYSTEM PROMPT".to_string(),
            model: "sonnet".to_string(),
            permission: crate::Permission::DenyAll,
            sandbox: false,
            max_turns: 1,
            timeout_secs: 30,
            fork_from: None,
        }
    }

    #[test]
    fn reasoning_cli_flags_deny_tools_and_mcp() {
        let binary = std::env::temp_dir().join("claude-reasoning-fake");
        let command = reasoning_builder(binary, &reasoning_request())
            .build_command()
            .expect("command");
        let args: Vec<String> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert!(args.iter().any(|arg| arg == "--print"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--permission-mode" && pair[1] == "dontAsk"));
        assert!(args.iter().any(|arg| arg == "--strict-mcp-config"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--mcp-config" && pair[1] == EMPTY_MCP_CONFIG));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--append-system-prompt" && pair[1] == "SYSTEM PROMPT"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--model" && pair[1] == "sonnet"));

        let start = args
            .iter()
            .position(|arg| arg == "--disallowed-tools")
            .expect("disallowed tools flag");
        let denied = &args[start + 1..];
        for tool in CLAUDE_BUILTIN_TOOLS {
            assert!(
                denied.iter().any(|arg| arg == tool),
                "tool {tool} is not disallowed"
            );
        }
    }

    #[test]
    fn empty_model_and_prompt_are_omitted() {
        let binary = std::env::temp_dir().join("claude-reasoning-fake");
        let mut request = reasoning_request();
        request.model.clear();
        request.prompt.clear();
        let command = reasoning_builder(binary, &request)
            .build_command()
            .expect("command");
        let args: Vec<String> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|arg| arg == "--model"));
        assert!(!args.iter().any(|arg| arg == "--append-system-prompt"));
    }

    #[test]
    fn outcome_keeps_text_usage_and_tool_evidence() {
        let outputs: Vec<ClaudeOutput> = serde_json::from_value(serde_json::json!([
            {
                "type": "assistant",
                "message": {
                    "id": "msg_1", "role": "assistant", "model": "claude",
                    "content": [
                        { "type": "text", "text": "narration" },
                        { "type": "tool_use", "id": "tool_1", "name": "Bash", "input": { "command": "ls" } }
                    ]
                },
                "session_id": "sess_1"
            },
            {
                "type": "result", "subtype": "success", "is_error": false,
                "duration_ms": 1, "duration_api_ms": 1, "num_turns": 1,
                "result": "final answer", "session_id": "sess_1", "total_cost_usd": 0.25,
                "usage": { "input_tokens": 10, "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3, "output_tokens": 7 }
            }
        ]))
        .expect("fixture");

        let outcome = build_outcome("sess_1", outputs).expect("outcome");
        assert_eq!(outcome.text, "narration");
        assert_eq!(outcome.turns, 1);
        assert_eq!(outcome.tool_events.len(), 1);
        assert!(outcome.tool_events[0].starts_with("Bash("));
        let usage = outcome.usage.expect("usage");
        assert_eq!(usage.input_tokens, 15);
        assert_eq!(usage.output_tokens, 7);
    }

    #[test]
    fn error_results_become_protocol_errors() {
        let outputs: Vec<ClaudeOutput> = serde_json::from_value(serde_json::json!([
            {
                "type": "result", "subtype": "error", "is_error": true,
                "duration_ms": 1, "duration_api_ms": 1, "num_turns": 1,
                "result": "rate limited", "session_id": "sess_1", "total_cost_usd": 0.0
            }
        ]))
        .expect("fixture");
        let error = build_outcome("sess_1", outputs).expect_err("error result");
        assert!(matches!(error, AgentError::Protocol(_)));
        assert!(error.to_string().contains("rate limited"));
    }
}

#[cfg(test)]
mod delegated_tests {
    use super::*;

    fn args_for(policy: ClaudeDelegatedPolicy, fork_from: Option<&str>) -> Vec<String> {
        let binary = std::env::temp_dir().join("claude-delegated-fake");
        delegated_builder(
            binary,
            &std::env::temp_dir().display().to_string(),
            "sonnet",
            &policy,
            fork_from,
        )
        .build_command()
        .expect("command")
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
    }

    fn denied(args: &[String]) -> Vec<String> {
        let start = args
            .iter()
            .position(|arg| arg == "--disallowed-tools")
            .expect("disallowed tools flag");
        args[start + 1..].to_vec()
    }

    #[test]
    fn delegated_deny_all_matches_the_reasoning_profile() {
        let policy = ClaudeDelegatedPolicy::for_permission(Permission::DenyAll);
        assert_eq!(policy.mode, PermissionMode::DontAsk);
        let args = args_for(policy, None);
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--permission-mode" && pair[1] == "dontAsk"));
        assert!(args.iter().any(|arg| arg == "--strict-mcp-config"));
        let disallowed = denied(&args);
        for tool in CLAUDE_BUILTIN_TOOLS {
            assert!(disallowed.iter().any(|arg| arg == tool), "{tool}");
        }
    }

    #[test]
    fn delegated_read_only_keeps_read_tools_and_disallows_writes() {
        let policy = ClaudeDelegatedPolicy::for_permission(Permission::ReadOnly);
        assert_eq!(policy.mode, PermissionMode::DontAsk);
        let args = args_for(policy, None);
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--permission-mode" && pair[1] == "dontAsk"));
        assert!(args.iter().any(|arg| arg == "--strict-mcp-config"));
        let disallowed = denied(&args);
        for tool in CLAUDE_WRITE_TOOLS {
            assert!(disallowed.iter().any(|arg| arg == tool), "{tool}");
        }
        for read_tool in CLAUDE_READ_TOOLS {
            assert!(
                !disallowed.iter().any(|arg| arg == read_tool),
                "{read_tool} must stay allowed"
            );
        }
    }

    #[test]
    fn delegated_ask_runs_read_only() {
        let policy = ClaudeDelegatedPolicy::for_permission(Permission::Ask);
        assert_eq!(policy.permission, Permission::ReadOnly);
        assert_eq!(policy.mode, PermissionMode::DontAsk);
        assert_eq!(policy.disallowed, CLAUDE_WRITE_TOOLS.to_vec());
    }

    #[test]
    fn delegated_allow_uses_bypass_permissions_without_a_tool_list() {
        let policy = ClaudeDelegatedPolicy::for_permission(Permission::Allow);
        assert_eq!(policy.mode, PermissionMode::BypassPermissions);
        let args = args_for(policy, None);
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--permission-mode" && pair[1] == "bypassPermissions"));
        assert!(args
            .iter()
            .any(|arg| arg == "--dangerously-skip-permissions"));
        assert!(!args.iter().any(|arg| arg == "--disallowed-tools"));
        assert!(!args.iter().any(|arg| arg == "--strict-mcp-config"));
    }

    #[test]
    fn delegated_fork_from_emits_resume_and_fork() {
        let policy = ClaudeDelegatedPolicy::for_permission(Permission::ReadOnly);
        let args = args_for(policy, Some("source-session"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--resume" && pair[1] == "source-session"));
        assert!(args.iter().any(|arg| arg == "--fork-session"));
        assert!(args.iter().any(|arg| arg == "--session-id"));
    }

    #[test]
    fn delegated_outcome_reports_the_vendor_session_id() {
        let outputs: Vec<ClaudeOutput> = serde_json::from_value(serde_json::json!([
            {
                "type": "result", "subtype": "success", "is_error": false,
                "duration_ms": 1, "duration_api_ms": 1, "num_turns": 2,
                "result": "done", "session_id": "vendor-session-9", "total_cost_usd": 0.0
            }
        ]))
        .expect("fixture");
        let outcome = build_outcome("local-id", outputs).expect("outcome");
        assert_eq!(outcome.session_id, "vendor-session-9");
        assert_eq!(outcome.turns, 2);
    }
}
