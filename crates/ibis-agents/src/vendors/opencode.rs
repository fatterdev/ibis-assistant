//! opencode adapter (`opencode-codes`).
//!
//! opencode speaks HTTP+SSE against a local `opencode serve` process. S4
//! covers detection/auth/handshake; S5 adds the strict reasoning session.
//!
//! # Reasoning constraints (verified against opencode 1.19.5)
//!
//! - A per-session `permission` rule `{permission:"*", pattern:"*",
//!   action:"deny"}` blocks every tool, including tools contributed by MCP
//!   servers that the user's global opencode config loads. The spike blocked
//!   both `bash` and a configured `strix-embed_*` MCP tool; without the rule
//!   the same prompts executed them.
//! - Every known built-in tool id is also passed as `tools: {id: false}`.
//! - The turn is one `prompt_async`; the adapter polls the authoritative
//!   message list (SSE is best-effort) and fails the call if any `tool` or
//!   `patch` part appears, so a tool that somehow executes is never silent.
//! - Timeout aborts the server-side turn (`POST /session/{id}/abort`). A
//!   managed `opencode serve` process is pooled and stopped by the idle reaper
//!   or by [`AgentBackend::shutdown`], never by a single session.
//!
//! # Managed server pool (R4)
//!
//! When no `url` is configured, sessions acquire a shared `opencode serve`
//! process keyed by `(binary, cwd)`. Each handle holds one reference; a handle
//! drop releases it. A background reaper stops a server after
//! [`MANAGED_SERVER_IDLE_TIMEOUT`] with no references, and
//! [`AgentBackend::shutdown`] stops every pooled server. The pool is
//! process-wide: `ibis-server` builds a fresh `AgentRegistry` per delegated
//! task, so a per-instance pool would spawn a new server per task and defeat
//! reuse. A configured `url` never spawns and never enters the pool.
//!
//! # Delegated constraints (S6)
//!
//! - `deny_all`: the wildcard deny ruleset + every known tool id disabled.
//! - `read_only`: wildcard deny + allow `read`, `glob`, `grep`, `list`,
//!   `webfetch`; the other categories stay denied. MCP tools stay denied by
//!   the wildcard (their permission names are not in the allow list).
//! - `ask`: the server approves the turn before starting the session, then the
//!   session runs `read_only`. Per-tool parking would need an `AgentSession`
//!   callback the frozen trait does not expose.
//! - `allow`: wildcard allow, with `question` denied (a headless run cannot
//!   answer it) and `external_directory` denied (the run stays bounded by the
//!   session's cwd). The user's global opencode ask rules are bypassed for the
//!   delegated run by design.
//! - `SessionRequest.sandbox` is informational: opencode runs the CLI in the
//!   session's cwd, not a container. The permission ruleset is the boundary.
//! - `fork_from` is history-preserving only for `allow`; 1.19.5 forks drop the
//!   per-session ruleset (`permission: null`) and `PATCH /session` is broken,
//!   so restricted policies start a fresh session under the requested policy.
//!   An `allow` fork inherits the server's default permission config (the
//!   user's global opencode ask rules apply), never a more permissive ruleset.
//!   `fork()` on a restricted session is a typed `Unsupported`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use opencode_codes::client_async::OpencodeClient;
use opencode_codes::protocol_generated::types::{
    Message, MessageWithParts, Part, PermissionAction, PermissionRule, PromptAsyncParams,
    PromptAsyncParamsPartsItem, Session, SessionCreateParams, SessionCreateParamsModel,
    SubtaskPartInputModel, TextPartInput, ToolState,
};

use crate::process;
use crate::session;
use crate::{
    AgentBackend, AgentError, AgentSession, AgentVendor, AuthStatus, BackendSettings, Detection,
    HealthReport, LoginFlow, ModelInfo, Permission, SessionOutcome, SessionRequest, UsageInfo,
};

/// Polling cadence for the authoritative message list.
const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// A managed `opencode serve` process is stopped after this long with no
/// session handle referencing it.
const MANAGED_SERVER_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a freshly spawned `opencode serve` gets to listen on its port.
const MANAGED_SERVER_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Built-in tool ids reported by `GET /experimental/tool/ids` on 1.19.5, plus
/// the historical `todoread`/`patch` aliases. Unknown future ids are still
/// blocked by the wildcard permission rule.
const BUILTIN_TOOL_IDS: [&str; 14] = [
    "invalid",
    "question",
    "bash",
    "read",
    "glob",
    "grep",
    "edit",
    "write",
    "task",
    "webfetch",
    "todowrite",
    "websearch",
    "skill",
    "apply_patch",
];

/// Permission categories from the opencode config schema. The wildcard rule
/// is the enforcement; these make the intent explicit and protect older
/// servers that may not expand `*`.
const DENIED_PERMISSIONS: [&str; 15] = [
    "bash",
    "doom_loop",
    "edit",
    "external_directory",
    "glob",
    "grep",
    "list",
    "lsp",
    "question",
    "read",
    "skill",
    "task",
    "todowrite",
    "webfetch",
    "websearch",
];

/// Permission categories a `read_only` delegated session keeps enabled.
///
/// `webfetch` is included because it only reads remote content. The post-turn
/// audit in `ibis-server` currently classifies `webfetch` as a write (it is
/// absent from `READ_TOOL_NAMES`); a read-only run that actually fetches a URL
/// therefore needs that classifier extended. The live smoke uses `read`/`grep`
/// only.
const READ_ONLY_PERMISSIONS: [&str; 5] = ["read", "glob", "grep", "list", "webfetch"];

/// Tool ids a `read_only` delegated session keeps enabled. The rest of
/// [`BUILTIN_TOOL_IDS`] is disabled in the prompt.
const READ_ONLY_TOOL_IDS: [&str; 5] = ["read", "glob", "grep", "list", "webfetch"];

pub(crate) struct OpencodeBackend {
    settings: BackendSettings,
}

impl OpencodeBackend {
    pub(crate) fn new(settings: BackendSettings) -> Self {
        Self { settings }
    }
}

#[async_trait]
impl AgentBackend for OpencodeBackend {
    fn vendor(&self) -> AgentVendor {
        AgentVendor::Opencode
    }

    fn settings(&self) -> &BackendSettings {
        &self.settings
    }

    async fn detect(&self) -> Detection {
        process::detect_vendor(AgentVendor::Opencode, &self.settings.binary).await
    }

    async fn auth_status(&self) -> AuthStatus {
        AuthStatus {
            exposed: false,
            authenticated: false,
            identity: String::new(),
            plan: String::new(),
            detail: "not exposed by opencode-codes; opencode keeps credentials in its own auth \
                     store (run `opencode auth login`)"
                .to_string(),
        }
    }

    async fn login_start(&self) -> Result<LoginFlow, AgentError> {
        Err(AgentError::Unsupported(
            "opencode-codes does not expose a login flow; authenticate with `opencode auth login` \
             in a terminal, then restart the server"
                .to_string(),
        ))
    }

    async fn login_status(&self, flow_id: &str) -> Result<LoginFlow, AgentError> {
        Err(AgentError::Unsupported(format!(
            "opencode-codes does not expose a login flow (id `{flow_id}`)"
        )))
    }

    async fn login_complete(&self, flow_id: &str, _code: &str) -> Result<LoginFlow, AgentError> {
        Err(AgentError::Unsupported(format!(
            "opencode-codes does not expose a login flow (id `{flow_id}`)"
        )))
    }

    async fn login_cancel(&self, flow_id: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported(format!(
            "opencode-codes does not expose a login flow (id `{flow_id}`)"
        )))
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, AgentError> {
        Err(AgentError::Unsupported(
            "opencode-codes does not expose a model catalog in S4; set `models.chat` on the \
             endpoint (for example `opencode/kimi-k2.5-free`)"
                .to_string(),
        ))
    }

    async fn usage(&self) -> Result<Option<UsageInfo>, AgentError> {
        Err(AgentError::Unsupported(
            "opencode-codes exposes no account usage endpoint".to_string(),
        ))
    }

    async fn health(&self) -> HealthReport {
        let detection = self.detect().await;
        let auth = self.auth_status().await;
        let mut report = super::health_from(detection, auth);

        let url = self.settings.url.trim();
        if !url.is_empty() {
            match probe_server(url).await {
                Ok(()) => {
                    report.healthy = true;
                    report.detail = format!("server reachable at {url}; {}", report.detail);
                }
                Err(error) => {
                    report.healthy = false;
                    report.detail =
                        format!("server unreachable at {url}: {error}; {}", report.detail);
                }
            }
        } else if report.healthy {
            report
                .detail
                .push_str("; server health not probed (no url configured)");
        }
        report
    }

    async fn start_session(
        &self,
        req: SessionRequest,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        session::start_session(self, req).await
    }

    async fn shutdown(&self) {
        // `ibis-server` builds a fresh `AgentRegistry` per delegated task, so
        // the pool must be process-wide for sequential tasks to reuse one
        // server. Draining it here is the app-level shutdown path.
        managed_server_pool().shutdown().await;
    }
}

/// Stops every managed `opencode serve` process in the process-wide pool.
/// Called by the app's graceful-shutdown path; safe to call more than once.
pub(crate) async fn shutdown_managed_servers() {
    managed_server_pool().shutdown().await;
}

/// Build the S5 reasoning session: a managed (or configured) server, a
/// deny-all session permission set, and one prompt.
pub(crate) async fn start_reasoning_session(
    backend: &dyn AgentBackend,
    req: SessionRequest,
) -> Result<Box<dyn AgentSession>, AgentError> {
    let settings = backend.settings();
    let cwd = req.cwd.trim().to_string();
    let (base_url, server) = resolve_server(settings, &cwd).await?;

    let client = OpencodeClient::builder()
        .base_url(&base_url)
        .directory(&cwd)
        .timeout(Duration::from_secs(req.timeout_secs.max(1)))
        .build()
        .map_err(|error| AgentError::Process(format!("opencode client setup failed: {error}")))?;

    let model = parse_model(&req.model)?;
    let session = client
        .create_session(&SessionCreateParams {
            title: Some("ibis reasoning".to_string()),
            permission: Some(deny_all_rules()),
            model: model.as_ref().map(ParsedModel::to_create_params),
            ..Default::default()
        })
        .await
        .map_err(map_opencode_error)?;

    let id = session.id;
    tracing::debug!(session = %id, model = %req.model, "created opencode reasoning session");

    Ok(Box::new(OpencodeReasoningSession {
        id,
        client,
        model,
        system: req.prompt,
        tools: disabled_tools(),
        timeout: Duration::from_secs(req.timeout_secs.max(1)),
        _server: server,
        aborted: AtomicBool::new(false),
    }))
}

/// Resolve the server for a session: a configured URL is used verbatim (no
/// spawn, no pool); otherwise acquire a pooled managed server keyed by
/// `(binary, cwd)`.
async fn resolve_server(
    settings: &BackendSettings,
    cwd: &str,
) -> Result<(String, Option<Arc<PooledServerHandle>>), AgentError> {
    let url = settings.url.trim();
    if !url.is_empty() {
        return Ok((url.to_string(), None));
    }
    if !settings.auto_start {
        return Err(AgentError::Unsupported(
            "opencode needs a server: set `url` in ai.agent_backends.opencode or enable auto_start"
                .to_string(),
        ));
    }
    let binary = process::resolve_binary(AgentVendor::Opencode, &settings.binary)?;
    let handle = managed_server_pool()
        .acquire(&binary, cwd, MANAGED_SERVER_STARTUP_TIMEOUT)
        .await?;
    let url = handle.url().to_string();
    tracing::debug!(url = %url, "acquired managed opencode server");
    Ok((url, Some(Arc::new(handle))))
}

/// The process-wide pool of managed `opencode serve` processes.
///
/// The pool is keyed by `(binary, cwd)`, so every opencode backend in the
/// process that resolves the same binary and cwd shares one server. It must be
/// process-wide rather than a field on `OpencodeBackend`: `ibis-server` builds
/// a fresh `AgentRegistry` for each delegated task (`agent_run.rs`), so a
/// per-instance pool would spawn a new server per task and defeat the reuse
/// this pool exists for. `OpencodeBackend::shutdown` drains it at app
/// shutdown. Two spellings of the same binary or workspace are canonicalized
/// into one key.
struct ManagedServerPool {
    state: Mutex<PoolState>,
    /// Serializes spawns so two concurrent acquires cannot spawn two servers
    /// for the same key. It is released as soon as the server is in the pool.
    spawn_guard: tokio::sync::Mutex<()>,
    idle_timeout: Duration,
    /// Wakes the reaper when a handle is released or the pool is shut down.
    notify: tokio::sync::Notify,
    reaper_started: AtomicBool,
}

#[derive(Default)]
struct PoolState {
    entries: BTreeMap<ManagedServerKey, PooledServerEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ManagedServerKey {
    binary: PathBuf,
    cwd: String,
}

impl ManagedServerKey {
    fn new(binary: &Path, cwd: &str) -> Self {
        // Canonicalize so two spellings of the same binary or workspace share
        // one server. A path that does not exist (for example a failed spawn
        // probe) falls back to its literal form.
        let binary = std::fs::canonicalize(binary).unwrap_or_else(|_| binary.to_path_buf());
        let cwd = cwd.trim();
        let cwd = if cwd.is_empty() {
            String::new()
        } else {
            std::fs::canonicalize(cwd)
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| cwd.to_string())
        };
        Self { binary, cwd }
    }
}

struct PooledServerEntry {
    server: ManagedOpencodeServer,
    refs: usize,
    last_used: Instant,
}

impl ManagedServerPool {
    fn new(idle_timeout: Duration) -> Self {
        Self {
            state: Mutex::new(PoolState::default()),
            spawn_guard: tokio::sync::Mutex::new(()),
            idle_timeout,
            notify: tokio::sync::Notify::new(),
            reaper_started: AtomicBool::new(false),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, PoolState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Acquire a handle to the pooled server for `(binary, cwd)`, spawning one
    /// if needed. A failed spawn leaves no entry behind, so the next acquire
    /// retries instead of inheriting a poisoned key.
    async fn acquire(
        self: &Arc<Self>,
        binary: &Path,
        cwd: &str,
        startup_timeout: Duration,
    ) -> Result<PooledServerHandle, AgentError> {
        self.ensure_reaper();
        let key = ManagedServerKey::new(binary, cwd);

        if let Some(handle) = self.try_reuse(&key).await {
            return Ok(handle);
        }

        // Only one spawn per pool at a time. The second check covers a
        // concurrent acquire that populated the entry while we waited.
        let _spawn_guard = self.spawn_guard.lock().await;
        if let Some(handle) = self.try_reuse(&key).await {
            return Ok(handle);
        }

        let server = ManagedOpencodeServer::spawn(binary, cwd, startup_timeout).await?;
        let url = server.url().to_string();
        {
            let mut state = self.lock_state();
            state.entries.insert(
                key.clone(),
                PooledServerEntry {
                    server,
                    refs: 1,
                    last_used: Instant::now(),
                },
            );
        }
        tracing::debug!(
            binary = %binary.display(),
            cwd,
            url = %url,
            "spawned managed opencode server"
        );
        self.notify.notify_one();
        Ok(PooledServerHandle {
            pool: Arc::clone(self),
            key,
            url,
        })
    }

    /// Reuse a live entry, dropping a dead one. The dead server is stopped
    /// outside the lock because `stop` is async.
    async fn try_reuse(self: &Arc<Self>, key: &ManagedServerKey) -> Option<PooledServerHandle> {
        let mut dead = None;
        let mut url = None;
        {
            let mut state = self.lock_state();
            if let Some(entry) = state.entries.get_mut(key) {
                if entry.server.is_alive() {
                    entry.refs = entry.refs.saturating_add(1);
                    entry.last_used = Instant::now();
                    url = Some(entry.server.url().to_string());
                }
            }
            if url.is_none() && state.entries.contains_key(key) {
                dead = state.entries.remove(key).map(|entry| entry.server);
            }
        }
        if let Some(mut server) = dead {
            tracing::debug!(
                url = server.url(),
                "discarding an exited managed opencode server"
            );
            server.stop().await;
        }
        url.map(|url| PooledServerHandle {
            pool: Arc::clone(self),
            key: key.clone(),
            url,
        })
    }

    /// Release one reference. The server stays in the pool until the reaper
    /// sees it idle for `idle_timeout`.
    fn release(&self, key: &ManagedServerKey) {
        {
            let mut state = self.lock_state();
            if let Some(entry) = state.entries.get_mut(key) {
                entry.refs = entry.refs.saturating_sub(1);
                entry.last_used = Instant::now();
            }
        }
        self.notify.notify_one();
    }

    /// Stop every pooled server. Called by `AgentBackend::shutdown`; safe to
    /// call repeatedly and while sessions still hold handles (their next call
    /// fails with a transport error, as a shutdown should). Taking the spawn
    /// guard waits for an in-flight spawn, so its server is drained too.
    async fn shutdown(&self) {
        let _spawn_guard = self.spawn_guard.lock().await;
        let servers: Vec<ManagedOpencodeServer> = {
            let mut state = self.lock_state();
            std::mem::take(&mut state.entries)
                .into_values()
                .map(|entry| entry.server)
                .collect()
        };
        for mut server in servers {
            tracing::debug!(
                url = server.url(),
                "stopping managed opencode server on shutdown"
            );
            server.stop().await;
        }
        self.notify.notify_one();
    }

    fn ensure_reaper(self: &Arc<Self>) {
        if self.reaper_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let pool = Arc::clone(self);
        tokio::spawn(async move { pool.reap_loop().await });
    }

    async fn reap_loop(self: Arc<Self>) {
        loop {
            // Register the wake-up before computing the deadline so a release
            // that races with the computation is never lost.
            let notified = self.notify.notified();
            let delay = self.next_reap_delay();
            tokio::select! {
                () = notified => {}
                () = tokio::time::sleep(delay) => {}
            }
            self.reap_idle().await;
        }
    }

    fn next_reap_delay(&self) -> Duration {
        let state = self.lock_state();
        let now = Instant::now();
        state
            .entries
            .values()
            .filter(|entry| entry.refs == 0)
            .map(|entry| (entry.last_used + self.idle_timeout).saturating_duration_since(now))
            .min()
            .unwrap_or(self.idle_timeout)
            .max(Duration::from_millis(10))
    }

    async fn reap_idle(&self) {
        let expired: Vec<ManagedOpencodeServer> = {
            let mut state = self.lock_state();
            let now = Instant::now();
            let keys: Vec<ManagedServerKey> = state
                .entries
                .iter()
                .filter(|(_, entry)| {
                    entry.refs == 0
                        && now.saturating_duration_since(entry.last_used) >= self.idle_timeout
                })
                .map(|(key, _)| key.clone())
                .collect();
            keys.into_iter()
                .filter_map(|key| state.entries.remove(&key).map(|entry| entry.server))
                .collect()
        };
        for mut server in expired {
            tracing::debug!(url = server.url(), "stopping idle managed opencode server");
            server.stop().await;
        }
    }
}

/// A reference to one pooled server. Dropping it releases the pool reference;
/// a fork clones the `Arc` around it so both sessions share one reference.
struct PooledServerHandle {
    pool: Arc<ManagedServerPool>,
    key: ManagedServerKey,
    url: String,
}

impl PooledServerHandle {
    fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for PooledServerHandle {
    fn drop(&mut self) {
        self.pool.release(&self.key);
    }
}

fn managed_server_pool() -> &'static Arc<ManagedServerPool> {
    static POOL: OnceLock<Arc<ManagedServerPool>> = OnceLock::new();
    POOL.get_or_init(|| Arc::new(ManagedServerPool::new(MANAGED_SERVER_IDLE_TIMEOUT)))
}

/// A managed `opencode serve` child that is torn down as a **process tree**.
///
/// The SDK's `ManagedServer` only kills the direct child. On Windows the
/// default `opencode` name resolves to a `.cmd`/Volta shim, so the real server
/// is a grandchild: killing the shim would leak the server and its stdout
/// pipe. This launcher spawns the CLI directly with null stdio, probes the
/// loopback port for readiness, and stops with `taskkill /T /F` on Windows.
struct ManagedOpencodeServer {
    child: tokio::process::Child,
    /// Read only by the Windows tree-kill path (`taskkill /PID`); the Unix
    /// path kills the process group instead.
    #[cfg_attr(not(windows), allow(dead_code))]
    pid: Option<u32>,
    url: String,
}

impl ManagedOpencodeServer {
    async fn spawn(
        binary: &Path,
        cwd: &str,
        startup_timeout: Duration,
    ) -> Result<Self, AgentError> {
        let port = free_loopback_port()?;
        let mut command = tokio::process::Command::new(binary);
        command
            .arg("serve")
            .arg("--hostname")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if !cwd.trim().is_empty() {
            command.current_dir(cwd);
        }
        process::configure_no_window(&mut command);
        let child = command.spawn().map_err(|error| {
            AgentError::Process(format!(
                "opencode serve failed to spawn `{}`: {error}",
                binary.display()
            ))
        })?;
        let pid = child.id();
        let url = format!("http://127.0.0.1:{port}");

        let deadline = Instant::now() + startup_timeout;
        loop {
            if Instant::now() >= deadline {
                let mut server = Self { child, pid, url };
                server.stop().await;
                return Err(AgentError::Timeout(format!(
                    "opencode serve did not listen on 127.0.0.1:{port} within {startup_timeout:?}"
                )));
            }
            match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                Ok(_) => break,
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }

        Ok(Self { child, pid, url })
    }

    fn url(&self) -> &str {
        &self.url
    }

    /// Whether the direct child is still running. `try_wait` reaps an exited
    /// child, so a later `stop`/`Drop` sees `Some` and skips the tree kill (the
    /// PID may already belong to an unrelated process).
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn stop(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        #[cfg(windows)]
        if let Some(pid) = self.pid {
            let mut command = tokio::process::Command::new("taskkill");
            command
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            process::configure_no_window(&mut command);
            let _ = command.status().await;
        }
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}

impl Drop for ManagedOpencodeServer {
    fn drop(&mut self) {
        // `Drop` cannot await; the explicit `stop` path is the normal one.
        // Skip the tree kill if the child already exited: the PID may have
        // been recycled and `taskkill /T` would hit an unrelated tree.
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        #[cfg(windows)]
        if let Some(pid) = self.pid {
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = self.child.start_kill();
    }
}

fn free_loopback_port() -> Result<u16, AgentError> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|error| {
        AgentError::Process(format!(
            "cannot reserve a loopback port for opencode: {error}"
        ))
    })?;
    let port = listener
        .local_addr()
        .map_err(|error| {
            AgentError::Process(format!("cannot read the reserved opencode port: {error}"))
        })?
        .port();
    drop(listener);
    Ok(port)
}

fn deny_all_rules() -> Vec<PermissionRule> {
    let mut rules = Vec::with_capacity(DENIED_PERMISSIONS.len() + 1);
    // The wildcard covers tools contributed by MCP servers and any tool id a
    // future opencode release adds.
    rules.push(PermissionRule {
        permission: "*".to_string(),
        pattern: "*".to_string(),
        action: PermissionAction::Deny,
    });
    for permission in DENIED_PERMISSIONS {
        rules.push(PermissionRule {
            permission: permission.to_string(),
            pattern: "*".to_string(),
            action: PermissionAction::Deny,
        });
    }
    rules
}

fn disabled_tools() -> BTreeMap<String, bool> {
    BUILTIN_TOOL_IDS
        .iter()
        .map(|id| ((*id).to_string(), false))
        .collect()
}

/// `<provider>/<model>` split once, because model ids may contain `/`
/// (`deepinfra/deepseek-ai/DeepSeek-V4.1-Flash`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedModel {
    provider_id: String,
    model_id: String,
}

impl ParsedModel {
    fn to_create_params(&self) -> SessionCreateParamsModel {
        SessionCreateParamsModel {
            id: self.model_id.clone(),
            provider_id: self.provider_id.clone(),
            variant: None,
        }
    }

    fn to_prompt_params(&self) -> SubtaskPartInputModel {
        SubtaskPartInputModel {
            provider_id: self.provider_id.clone(),
            model_id: self.model_id.clone(),
        }
    }
}

fn parse_model(model: &str) -> Result<Option<ParsedModel>, AgentError> {
    let model = model.trim();
    if model.is_empty() {
        return Ok(None);
    }
    let (provider, id) = model.split_once('/').ok_or_else(|| {
        AgentError::Protocol(format!(
            "opencode model `{model}` must be `<provider>/<model>` (for example \
             `opencode/deepseek-v4.1-flash-free`)"
        ))
    })?;
    if provider.is_empty() || id.is_empty() {
        return Err(AgentError::Protocol(format!(
            "opencode model `{model}` must be `<provider>/<model>`"
        )));
    }
    Ok(Some(ParsedModel {
        provider_id: provider.to_string(),
        model_id: id.to_string(),
    }))
}

fn map_opencode_error(error: opencode_codes::Error) -> AgentError {
    match error {
        opencode_codes::Error::Http { status, body } => AgentError::Process(format!(
            "opencode HTTP {status}: {}",
            process::truncate(body.trim(), 300)
        )),
        opencode_codes::Error::Transport(error) => {
            AgentError::Process(format!("opencode transport: {error}"))
        }
        opencode_codes::Error::Serde(error) => {
            AgentError::Protocol(format!("opencode JSON: {error}"))
        }
        opencode_codes::Error::Sse(error) => AgentError::Protocol(format!("opencode SSE: {error}")),
        opencode_codes::Error::Server(error) => {
            AgentError::Process(format!("opencode server: {error}"))
        }
    }
}

struct OpencodeReasoningSession {
    id: String,
    client: OpencodeClient,
    model: Option<ParsedModel>,
    system: String,
    tools: BTreeMap<String, bool>,
    timeout: Duration,
    /// Held for the session's lifetime so the pooled server is not reaped
    /// while a turn is in flight. Released by `Drop`.
    _server: Option<Arc<PooledServerHandle>>,
    aborted: AtomicBool,
}

impl OpencodeReasoningSession {
    async fn snapshot_ids(&self) -> Result<HashSet<String>, AgentError> {
        list_message_ids(&self.client, &self.id).await
    }

    async fn wait_for_turn(&self, before: &HashSet<String>) -> Result<SessionOutcome, AgentError> {
        let deadline = Instant::now() + self.timeout;
        loop {
            if self.aborted.load(Ordering::SeqCst) {
                let _ = self.client.abort(&self.id).await;
                return Err(AgentError::Denied(
                    "opencode reasoning session was aborted".to_string(),
                ));
            }

            let messages = self
                .client
                .list_messages(&self.id)
                .await
                .map_err(map_opencode_error)?;
            let fresh: Vec<&MessageWithParts> = messages
                .iter()
                .filter(|message| is_new_assistant(message, before))
                .collect();

            if let Some(last) = fresh.last() {
                if let Message::Assistant(assistant) = &last.info {
                    if let Some(error) = &assistant.error {
                        return Err(AgentError::Protocol(format!(
                            "opencode assistant error: {}",
                            serde_json::to_string(error)
                                .unwrap_or_else(|_| "unserializable error".to_string())
                        )));
                    }
                    let finished = assistant.time.completed.is_some();
                    let tool_turn = assistant.finish.as_deref() == Some("tool-calls");
                    if finished && !tool_turn {
                        return Ok(build_outcome(&self.id, &fresh));
                    }
                }
            }

            if Instant::now() >= deadline {
                let _ = self.client.abort(&self.id).await;
                return Err(AgentError::Timeout(format!(
                    "opencode session `{}` did not finish within {:?}",
                    self.id, self.timeout
                )));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

#[async_trait]
impl AgentSession for OpencodeReasoningSession {
    fn id(&self) -> &str {
        &self.id
    }

    async fn run(&self, prompt: &str) -> Result<SessionOutcome, AgentError> {
        if self.aborted.load(Ordering::SeqCst) {
            return Err(AgentError::Denied(
                "opencode reasoning session was aborted".to_string(),
            ));
        }
        let before = self.snapshot_ids().await?;
        let params = PromptAsyncParams {
            parts: vec![PromptAsyncParamsPartsItem::Text(TextPartInput {
                text: prompt.to_string(),
                ..Default::default()
            })],
            system: Some(self.system.clone()),
            tools: Some(self.tools.clone()),
            model: self.model.as_ref().map(ParsedModel::to_prompt_params),
            ..Default::default()
        };
        self.client
            .prompt_async(&self.id, &params)
            .await
            .map_err(map_opencode_error)?;
        self.wait_for_turn(&before).await
    }

    async fn abort(&self) -> Result<(), AgentError> {
        self.aborted.store(true, Ordering::SeqCst);
        let _ = self.client.abort(&self.id).await;
        Ok(())
    }

    async fn fork(&self) -> Result<Box<dyn AgentSession>, AgentError> {
        Err(AgentError::Unsupported(
            "opencode reasoning sessions are single-use; delegated-run forks land in S6"
                .to_string(),
        ))
    }
}

/// Delegated (S6) policy: the per-session permission ruleset and the
/// per-prompt tool enable/disable map.
#[derive(Debug, Clone, PartialEq)]
struct OpencodeDelegatedPolicy {
    /// Effective policy (an `ask` turn-level approval runs as `read_only`).
    permission: Permission,
    /// `None` = the server's default permission config (allow).
    rules: Option<Vec<PermissionRule>>,
    /// `None` = every tool enabled (allow).
    tools: Option<BTreeMap<String, bool>>,
}

impl OpencodeDelegatedPolicy {
    fn for_permission(permission: Permission) -> Self {
        match permission {
            Permission::DenyAll => Self {
                permission,
                rules: Some(deny_all_rules()),
                tools: Some(disabled_tools()),
            },
            // The server parks an `ask` turn before the session starts, so the
            // session itself runs read-only. Per-tool parking needs an
            // `AgentSession` callback the frozen trait does not expose.
            Permission::ReadOnly | Permission::Ask => Self {
                permission: Permission::ReadOnly,
                rules: Some(read_only_rules()),
                tools: Some(read_only_tools()),
            },
            Permission::Allow => Self {
                permission,
                rules: Some(allow_rules()),
                tools: Some(allow_tools()),
            },
        }
    }
}

fn read_only_rules() -> Vec<PermissionRule> {
    let mut rules = Vec::with_capacity(READ_ONLY_PERMISSIONS.len() + 1);
    // The wildcard deny covers MCP tools and future categories; the explicit
    // allow rules are more specific and win (verified against 1.19.5).
    rules.push(PermissionRule {
        permission: "*".to_string(),
        pattern: "*".to_string(),
        action: PermissionAction::Deny,
    });
    for permission in READ_ONLY_PERMISSIONS {
        rules.push(PermissionRule {
            permission: permission.to_string(),
            pattern: "*".to_string(),
            action: PermissionAction::Allow,
        });
    }
    rules
}

fn read_only_tools() -> BTreeMap<String, bool> {
    let mut tools = disabled_tools();
    for id in READ_ONLY_TOOL_IDS {
        tools.insert(id.to_string(), true);
    }
    tools
}

fn allow_rules() -> Vec<PermissionRule> {
    vec![
        PermissionRule {
            permission: "*".to_string(),
            pattern: "*".to_string(),
            action: PermissionAction::Allow,
        },
        // No human can answer a headless question, and the delegated run is
        // bounded to the session's cwd.
        PermissionRule {
            permission: "question".to_string(),
            pattern: "*".to_string(),
            action: PermissionAction::Deny,
        },
        PermissionRule {
            permission: "external_directory".to_string(),
            pattern: "*".to_string(),
            action: PermissionAction::Deny,
        },
    ]
}

fn allow_tools() -> BTreeMap<String, bool> {
    BTreeMap::from([("question".to_string(), false)])
}

/// Build the S6 delegated session: a managed (or configured) server, the
/// policy's session permission ruleset, and a multi-turn agent run.
pub(crate) async fn start_delegated_session(
    backend: &dyn AgentBackend,
    req: SessionRequest,
) -> Result<Box<dyn AgentSession>, AgentError> {
    let settings = backend.settings();
    let cwd = req.cwd.trim().to_string();
    let policy = OpencodeDelegatedPolicy::for_permission(req.permission);
    let (base_url, server) = resolve_server(settings, &cwd).await?;

    let client = OpencodeClient::builder()
        .base_url(&base_url)
        .directory(&cwd)
        .timeout(Duration::from_secs(req.timeout_secs.max(1)))
        .build()
        .map_err(|error| AgentError::Process(format!("opencode client setup failed: {error}")))?;

    let model = parse_model(&req.model)?;
    let session = create_delegated_session(&client, &req, &model, &policy).await?;
    tracing::debug!(
        session = %session.id,
        policy = policy.permission.as_str(),
        "created opencode delegated session"
    );

    Ok(Box::new(OpencodeDelegatedSession {
        id: session.id,
        client,
        model,
        policy,
        timeout: Duration::from_secs(req.timeout_secs.max(1)),
        max_turns: req.max_turns.max(2),
        server,
        aborted: AtomicBool::new(false),
    }))
}

async fn create_delegated_session(
    client: &OpencodeClient,
    req: &SessionRequest,
    model: &Option<ParsedModel>,
    policy: &OpencodeDelegatedPolicy,
) -> Result<Session, AgentError> {
    if let Some(fork_from) = req
        .fork_from
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if policy.permission == Permission::Allow {
            // A fork preserves the whole history; with `allow` the server's
            // default permission (or the source session's ruleset) is never
            // more permissive than the requested policy.
            return client
                .fork_session(fork_from)
                .await
                .map_err(map_opencode_error);
        }
        // opencode 1.19.5 forks return `permission: null` (the per-session
        // ruleset is not copied) and `PATCH /session` is broken. Carrying the
        // prior context would silently drop the requested policy, so start a
        // fresh session under the policy and say so.
        tracing::warn!(
            fork_from,
            policy = policy.permission.as_str(),
            "opencode fork does not preserve the per-session permission ruleset; \
             starting a fresh session with the requested policy (prior context not carried)"
        );
    }

    client
        .create_session(&SessionCreateParams {
            title: Some(format!(
                "ibis delegated: {}",
                process::truncate(req.prompt.trim(), 60)
            )),
            permission: policy.rules.clone(),
            model: model.as_ref().map(ParsedModel::to_create_params),
            ..Default::default()
        })
        .await
        .map_err(map_opencode_error)
}

struct OpencodeDelegatedSession {
    id: String,
    client: OpencodeClient,
    model: Option<ParsedModel>,
    policy: OpencodeDelegatedPolicy,
    timeout: Duration,
    max_turns: u32,
    /// A fork clones the `Arc`, so both sessions share one pool reference and
    /// the server survives until the last session drops.
    server: Option<Arc<PooledServerHandle>>,
    aborted: AtomicBool,
}

impl OpencodeDelegatedSession {
    async fn wait_for_turn(&self, before: &HashSet<String>) -> Result<SessionOutcome, AgentError> {
        let deadline = Instant::now() + self.timeout;
        loop {
            if self.aborted.load(Ordering::SeqCst) {
                let _ = self.client.abort(&self.id).await;
                return Err(AgentError::Denied(
                    "opencode delegated session was aborted".to_string(),
                ));
            }

            let messages = self
                .client
                .list_messages(&self.id)
                .await
                .map_err(map_opencode_error)?;
            let fresh: Vec<&MessageWithParts> = messages
                .iter()
                .filter(|message| is_new_assistant(message, before))
                .collect();

            let turns = count_turns(&fresh);
            if turns > self.max_turns {
                let _ = self.client.abort(&self.id).await;
                return Err(AgentError::Denied(format!(
                    "opencode session `{}` exceeded the turn budget: {turns} step(s) for \
                     max_turns {}",
                    self.id, self.max_turns
                )));
            }

            if let Some(last) = fresh.last() {
                if let Message::Assistant(assistant) = &last.info {
                    if let Some(error) = &assistant.error {
                        return Err(AgentError::Protocol(format!(
                            "opencode assistant error: {}",
                            serde_json::to_string(error)
                                .unwrap_or_else(|_| "unserializable error".to_string())
                        )));
                    }
                    let finished = assistant.time.completed.is_some();
                    let tool_turn = assistant.finish.as_deref() == Some("tool-calls");
                    if finished && !tool_turn {
                        return Ok(build_outcome(&self.id, &fresh));
                    }
                }
            }

            if Instant::now() >= deadline {
                let _ = self.client.abort(&self.id).await;
                return Err(AgentError::Timeout(format!(
                    "opencode session `{}` did not finish within {:?}",
                    self.id, self.timeout
                )));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

#[async_trait]
impl AgentSession for OpencodeDelegatedSession {
    fn id(&self) -> &str {
        &self.id
    }

    async fn run(&self, prompt: &str) -> Result<SessionOutcome, AgentError> {
        if self.aborted.load(Ordering::SeqCst) {
            return Err(AgentError::Denied(
                "opencode delegated session was aborted".to_string(),
            ));
        }
        let before = list_message_ids(&self.client, &self.id).await?;
        let params = PromptAsyncParams {
            parts: vec![PromptAsyncParamsPartsItem::Text(TextPartInput {
                text: prompt.to_string(),
                ..Default::default()
            })],
            tools: self.policy.tools.clone(),
            model: self.model.as_ref().map(ParsedModel::to_prompt_params),
            ..Default::default()
        };
        self.client
            .prompt_async(&self.id, &params)
            .await
            .map_err(map_opencode_error)?;
        self.wait_for_turn(&before).await
    }

    async fn abort(&self) -> Result<(), AgentError> {
        self.aborted.store(true, Ordering::SeqCst);
        let _ = self.client.abort(&self.id).await;
        // The pooled server is released when the session (and any fork) drops.
        Ok(())
    }

    async fn fork(&self) -> Result<Box<dyn AgentSession>, AgentError> {
        if self.policy.permission != Permission::Allow {
            return Err(AgentError::Unsupported(format!(
                "opencode session `{}`: forking would drop the per-session `{}` permission \
                 ruleset (1.19.5 forks return `permission: null` and PATCH /session is broken); \
                 use `fork_from` to start a fresh session under the same policy",
                self.id,
                self.policy.permission.as_str()
            )));
        }
        let forked = self
            .client
            .fork_session(&self.id)
            .await
            .map_err(map_opencode_error)?;
        Ok(Box::new(Self {
            id: forked.id,
            client: self.client.clone(),
            model: self.model.clone(),
            policy: self.policy.clone(),
            timeout: self.timeout,
            max_turns: self.max_turns,
            server: self.server.clone(),
            aborted: AtomicBool::new(false),
        }))
    }
}

async fn list_message_ids(
    client: &OpencodeClient,
    session_id: &str,
) -> Result<HashSet<String>, AgentError> {
    let messages = client
        .list_messages(session_id)
        .await
        .map_err(map_opencode_error)?;
    Ok(messages.iter().filter_map(message_id).collect())
}

fn count_turns(messages: &[&MessageWithParts]) -> u32 {
    let mut turns = 0u32;
    for message in messages {
        for part in &message.parts {
            if matches!(part, Part::StepFinish(_)) {
                turns = turns.saturating_add(1);
            }
        }
    }
    turns
}

fn message_id(message: &MessageWithParts) -> Option<String> {
    match &message.info {
        Message::Assistant(assistant) => Some(assistant.id.clone()),
        Message::User(user) => Some(user.id.clone()),
    }
}

fn is_new_assistant(message: &MessageWithParts, before: &HashSet<String>) -> bool {
    match &message.info {
        Message::Assistant(assistant) => !before.contains(&assistant.id),
        Message::User(_) => false,
    }
}

fn build_outcome(session_id: &str, messages: &[&MessageWithParts]) -> SessionOutcome {
    let mut tool_events = Vec::new();
    let mut turns = 0u32;
    let mut requests = 0u64;
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut cost = 0.0f64;

    for message in messages {
        if let Message::Assistant(assistant) = &message.info {
            requests += 1;
            input_tokens = input_tokens.saturating_add(f64_to_u64(
                assistant.tokens.input + assistant.tokens.cache.read,
            ));
            output_tokens = output_tokens.saturating_add(f64_to_u64(assistant.tokens.output));
            cost += assistant.cost.max(0.0);
        }
        for part in &message.parts {
            match part {
                Part::StepFinish(_) => turns += 1,
                Part::Tool(tool) => match &tool.state {
                    ToolState::Completed(state) => tool_events.push(format!(
                        "{}({}) completed ({} output chars)",
                        tool.tool,
                        summarize_input(&state.input),
                        state.output.chars().count()
                    )),
                    ToolState::Error(state) => tool_events.push(format!(
                        "{}({}) failed: {}",
                        tool.tool,
                        summarize_input(&state.input),
                        process::truncate(&state.error, 160)
                    )),
                    ToolState::Pending(_) | ToolState::Running(_) => {}
                },
                Part::Patch(patch) => {
                    tool_events.push(format!("patch({} files)", patch.files.len()));
                }
                Part::Subtask(subtask) => {
                    tool_events.push(format!("subtask({})", subtask.agent));
                }
                _ => {}
            }
        }
    }

    // The final assistant message is the answer; earlier messages are
    // tool-call narration.
    let mut text = String::new();
    for message in messages.iter().rev() {
        let candidate: String = message
            .parts
            .iter()
            .filter_map(|part| match part {
                Part::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect();
        if !candidate.trim().is_empty() {
            text = candidate;
            break;
        }
    }

    if turns == 0 {
        turns = u32::try_from(messages.len()).unwrap_or(u32::MAX);
    }

    SessionOutcome {
        session_id: session_id.to_string(),
        text,
        turns,
        usage: (requests > 0).then_some(UsageInfo {
            requests,
            input_tokens,
            output_tokens,
            quota: String::new(),
            detail: format!("opencode session cost ${cost:.6}"),
            ..UsageInfo::default()
        }),
        tool_events,
    }
}

fn f64_to_u64(value: f64) -> u64 {
    if value.is_finite() && value > 0.0 {
        value.round() as u64
    } else {
        0
    }
}

fn summarize_input(input: &serde_json::Map<String, serde_json::Value>) -> String {
    let raw = serde_json::Value::Object(input.clone()).to_string();
    process::truncate(&raw, 120)
}

/// Best-effort TCP reachability probe for a configured server URL. The HTTP
/// health endpoint itself is exercised by the S5/S6 launcher.
async fn probe_server(url: &str) -> Result<(), String> {
    let (host, port) = parse_host_port(url)?;
    match tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(format!("cannot connect to {host}:{port}: {error}")),
        Err(_) => Err(format!("connect to {host}:{port} timed out")),
    }
}

fn parse_host_port(url: &str) -> Result<(String, u16), String> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .ok_or_else(|| "URL must start with http:// or https://".to_string())?;
    let authority = rest.split('/').next().unwrap_or(rest);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => (
            host.to_string(),
            port.parse::<u16>()
                .map_err(|error| format!("invalid port: {error}"))?,
        ),
        _ => (
            authority.to_string(),
            if url.starts_with("https://") { 443 } else { 80 },
        ),
    };
    if host.is_empty() {
        return Err("URL has no host".to_string());
    }
    Ok((
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .to_string(),
        port,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_and_https_urls() {
        assert_eq!(
            parse_host_port("http://127.0.0.1:4096").unwrap(),
            ("127.0.0.1".to_string(), 4096)
        );
        assert_eq!(
            parse_host_port("https://opencode.example.test/v1").unwrap(),
            ("opencode.example.test".to_string(), 443)
        );
        assert_eq!(
            parse_host_port("http://localhost").unwrap(),
            ("localhost".to_string(), 80)
        );
        assert!(parse_host_port("127.0.0.1:4096").is_err());
    }

    #[tokio::test]
    async fn auth_status_is_honest_about_the_sdk_gap() {
        let backend = OpencodeBackend::new(BackendSettings::for_vendor(AgentVendor::Opencode));
        let auth = backend.auth_status().await;
        assert!(!auth.exposed);
        assert!(!auth.authenticated);
        assert!(auth.detail.contains("not exposed by opencode-codes"));
    }

    #[test]
    fn reasoning_permission_set_denies_every_category_and_the_wildcard() {
        let rules = deny_all_rules();
        assert_eq!(rules.len(), DENIED_PERMISSIONS.len() + 1);
        assert!(rules
            .iter()
            .all(|rule| rule.action == PermissionAction::Deny));
        assert!(rules
            .iter()
            .any(|rule| rule.permission == "*" && rule.pattern == "*"));
        for permission in DENIED_PERMISSIONS {
            assert!(
                rules.iter().any(|rule| rule.permission == permission),
                "missing deny rule for {permission}"
            );
        }
    }

    #[test]
    fn reasoning_disables_every_known_tool_id() {
        let tools = disabled_tools();
        assert_eq!(tools.len(), BUILTIN_TOOL_IDS.len());
        assert!(tools.values().all(|enabled| !enabled));
        assert_eq!(tools.get("bash"), Some(&false));
        assert_eq!(tools.get("apply_patch"), Some(&false));
    }

    #[test]
    fn model_parsing_splits_on_the_first_slash_only() {
        let model = parse_model("deepinfra/deepseek-ai/DeepSeek-V4.1-Flash")
            .expect("valid")
            .expect("some");
        assert_eq!(model.provider_id, "deepinfra");
        assert_eq!(model.model_id, "deepseek-ai/DeepSeek-V4.1-Flash");
        assert_eq!(
            model.to_create_params(),
            SessionCreateParamsModel {
                id: "deepseek-ai/DeepSeek-V4.1-Flash".to_string(),
                provider_id: "deepinfra".to_string(),
                variant: None,
            }
        );
        assert_eq!(parse_model("   ").expect("empty is fine"), None);
        assert!(parse_model("no-slash").is_err());
        assert!(parse_model("/model").is_err());
        assert!(parse_model("provider/").is_err());
    }

    #[test]
    fn outcome_uses_the_final_text_and_reports_tool_parts() {
        let messages: Vec<MessageWithParts> = serde_json::from_value(serde_json::json!([
            {
                "info": {
                    "id": "msg_1", "sessionID": "ses_1", "role": "assistant",
                    "time": { "created": 1, "completed": 2 },
                    "parentID": "msg_0", "modelID": "m", "providerID": "p",
                    "mode": "build", "agent": "build",
                    "path": { "cwd": "/tmp", "root": "/" },
                    "cost": 0.5, "tokens": { "input": 10, "output": 2, "reasoning": 0, "cache": { "read": 3, "write": 0 } }
                },
                "parts": [
                    { "id": "p1", "messageID": "msg_1", "sessionID": "ses_1", "type": "text", "text": "narration" },
                    { "id": "p2", "messageID": "msg_1", "sessionID": "ses_1", "type": "tool", "callID": "c1", "tool": "bash",
                      "state": { "status": "completed", "input": { "command": "ls" }, "metadata": {}, "output": "x", "title": "", "time": { "start": 1, "end": 2 } } },
                    { "id": "p3", "messageID": "msg_1", "sessionID": "ses_1", "type": "step-finish", "reason": "tool-calls", "cost": 0.5,
                      "tokens": { "input": 10, "output": 2, "reasoning": 0, "cache": { "read": 3, "write": 0 } } }
                ]
            },
            {
                "info": {
                    "id": "msg_2", "sessionID": "ses_1", "role": "assistant",
                    "time": { "created": 3, "completed": 4 },
                    "parentID": "msg_0", "modelID": "m", "providerID": "p",
                    "mode": "build", "agent": "build",
                    "path": { "cwd": "/tmp", "root": "/" },
                    "cost": 0.25, "tokens": { "input": 5, "output": 7, "reasoning": 0, "cache": { "read": 0, "write": 0 } }
                },
                "parts": [
                    { "id": "p4", "messageID": "msg_2", "sessionID": "ses_1", "type": "text", "text": "final answer" },
                    { "id": "p5", "messageID": "msg_2", "sessionID": "ses_1", "type": "step-finish", "reason": "stop", "cost": 0.25,
                      "tokens": { "input": 5, "output": 7, "reasoning": 0, "cache": { "read": 0, "write": 0 } } }
                ]
            }
        ]))
        .expect("fixture");

        let refs: Vec<&MessageWithParts> = messages.iter().collect();
        let outcome = build_outcome("ses_1", &refs);
        assert_eq!(outcome.text, "final answer");
        assert_eq!(outcome.turns, 2);
        assert_eq!(outcome.tool_events.len(), 1);
        assert!(outcome.tool_events[0].starts_with("bash("));
        let usage = outcome.usage.expect("usage");
        assert_eq!(usage.requests, 2);
        assert_eq!(usage.input_tokens, 18); // (10 + 3) + 5
        assert_eq!(usage.output_tokens, 9);
    }

    #[test]
    fn delegated_deny_all_uses_the_reasoning_ruleset() {
        let policy = OpencodeDelegatedPolicy::for_permission(Permission::DenyAll);
        assert_eq!(policy.permission, Permission::DenyAll);
        let rules = policy.rules.expect("rules");
        assert!(rules
            .iter()
            .any(|rule| rule.permission == "*" && rule.action == PermissionAction::Deny));
        let tools = policy.tools.expect("tools");
        assert!(tools.values().all(|enabled| !enabled));
        assert_eq!(tools.get("bash"), Some(&false));
    }

    #[test]
    fn delegated_read_only_allows_only_read_tools() {
        let policy = OpencodeDelegatedPolicy::for_permission(Permission::ReadOnly);
        assert_eq!(policy.permission, Permission::ReadOnly);
        let rules = policy.rules.expect("rules");
        assert!(rules
            .iter()
            .any(|rule| rule.permission == "*" && rule.action == PermissionAction::Deny));
        for allowed in READ_ONLY_PERMISSIONS {
            assert!(
                rules.iter().any(
                    |rule| rule.permission == allowed && rule.action == PermissionAction::Allow
                ),
                "missing allow rule for {allowed}"
            );
        }
        let tools = policy.tools.expect("tools");
        for allowed in READ_ONLY_TOOL_IDS {
            assert_eq!(tools.get(allowed), Some(&true), "{allowed} must be enabled");
        }
        for denied in ["bash", "edit", "write", "apply_patch", "task", "question"] {
            assert_eq!(tools.get(denied), Some(&false), "{denied} must be disabled");
        }
    }

    #[test]
    fn delegated_ask_runs_read_only() {
        let policy = OpencodeDelegatedPolicy::for_permission(Permission::Ask);
        assert_eq!(policy.permission, Permission::ReadOnly);
        assert_eq!(
            policy.tools.expect("tools").get("bash"),
            Some(&false),
            "ask must not run bash after the turn-level approval"
        );
    }

    #[test]
    fn delegated_allow_uses_wildcard_allow_and_hides_questions() {
        let policy = OpencodeDelegatedPolicy::for_permission(Permission::Allow);
        assert_eq!(policy.permission, Permission::Allow);
        let rules = policy.rules.expect("rules");
        assert!(rules
            .iter()
            .any(|rule| rule.permission == "*" && rule.action == PermissionAction::Allow));
        assert!(rules
            .iter()
            .any(|rule| rule.permission == "external_directory"
                && rule.action == PermissionAction::Deny));
        assert_eq!(
            policy.tools.expect("tools").get("question"),
            Some(&false),
            "a headless run cannot answer questions"
        );
    }

    /// The fake servers bind loopback ports and the process-kill checks are
    /// global, so the pool tests serialize on this lock.
    static POOL_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A fake `opencode serve` used by the pool tests.
    ///
    /// The listener is a Node script that binds the `--port` passed by
    /// `ManagedOpencodeServer::spawn`. On Windows the script runs through a
    /// `.cmd` shim, so the listener is a **grandchild** exactly like the real
    /// Volta shim: closing the port proves the process-tree kill, not just the
    /// direct-child kill. On Unix the shim `exec`s Node.
    struct FakeOpencode {
        _dir: tempfile::TempDir,
        binary: PathBuf,
        cwd_a: PathBuf,
        cwd_b: PathBuf,
    }

    impl FakeOpencode {
        fn new() -> Option<Self> {
            if !node_available() {
                eprintln!("SKIP opencode pool test: `node` is not on PATH");
                return None;
            }
            let dir = tempfile::tempdir().expect("tempdir");
            let script = dir.path().join("fake-opencode-server.js");
            std::fs::write(&script, FAKE_OPENCODE_SERVER_JS).expect("fake server script");
            let cwd_a = dir.path().join("workspace-a");
            let cwd_b = dir.path().join("workspace-b");
            std::fs::create_dir_all(&cwd_a).expect("workspace a");
            std::fs::create_dir_all(&cwd_b).expect("workspace b");

            #[cfg(windows)]
            let binary = {
                let path = dir.path().join("fake-opencode.cmd");
                std::fs::write(
                    &path,
                    "@echo off\r\nnode \"%~dp0fake-opencode-server.js\" %*\r\n",
                )
                .expect("fake server shim");
                path
            };
            #[cfg(unix)]
            let binary = {
                use std::os::unix::fs::PermissionsExt;
                let path = dir.path().join("fake-opencode");
                std::fs::write(
                    &path,
                    "#!/bin/sh\nexec node \"$(dirname \"$0\")/fake-opencode-server.js\" \"$@\"\n",
                )
                .expect("fake server shim");
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod fake server");
                path
            };

            Some(Self {
                _dir: dir,
                binary,
                cwd_a,
                cwd_b,
            })
        }

        fn binary(&self) -> &Path {
            &self.binary
        }

        fn cwd_a(&self) -> String {
            self.cwd_a.display().to_string()
        }

        fn cwd_b(&self) -> String {
            self.cwd_b.display().to_string()
        }
    }

    const FAKE_OPENCODE_SERVER_JS: &str = r#"
const net = require("net");
const args = process.argv.slice(2);
let port = 0;
for (let i = 0; i < args.length; i++) {
  if (args[i] === "--port") {
    port = Number.parseInt(args[++i], 10);
  }
}
if (!port) process.exit(2);
const server = net.createServer((socket) => socket.end());
server.on("error", () => process.exit(3));
server.listen(port, "127.0.0.1");
"#;

    fn node_available() -> bool {
        std::process::Command::new("node")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    async fn port_is_open(url: &str) -> bool {
        let Ok((host, port)) = parse_host_port(url) else {
            return false;
        };
        matches!(
            tokio::time::timeout(
                Duration::from_millis(500),
                tokio::net::TcpStream::connect((host.as_str(), port)),
            )
            .await,
            Ok(Ok(_))
        )
    }

    async fn wait_for_port_closed(url: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !port_is_open(url).await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        !port_is_open(url).await
    }

    #[tokio::test]
    async fn managed_server_pool_reuses_one_process_for_sequential_acquires() {
        let _guard = POOL_TEST_LOCK.lock().await;
        let Some(fake) = FakeOpencode::new() else {
            return;
        };
        let pool = Arc::new(ManagedServerPool::new(Duration::from_secs(30)));
        let cwd = fake.cwd_a();

        let first = pool
            .acquire(fake.binary(), &cwd, Duration::from_secs(10))
            .await
            .expect("first acquire");
        let url = first.url().to_string();
        assert!(
            port_is_open(&url).await,
            "the fake server must listen at {url}"
        );
        drop(first);

        let second = pool
            .acquire(fake.binary(), &cwd, Duration::from_secs(10))
            .await
            .expect("second acquire");
        assert_eq!(
            second.url(),
            url,
            "the second acquire must reuse the same process"
        );
        drop(second);

        pool.shutdown().await;
        assert!(
            wait_for_port_closed(&url, Duration::from_secs(5)).await,
            "backend shutdown must stop the reused server"
        );
    }

    #[tokio::test]
    async fn managed_server_pool_stops_idle_servers() {
        let _guard = POOL_TEST_LOCK.lock().await;
        let Some(fake) = FakeOpencode::new() else {
            return;
        };
        let pool = Arc::new(ManagedServerPool::new(Duration::from_millis(150)));
        let cwd = fake.cwd_a();

        let handle = pool
            .acquire(fake.binary(), &cwd, Duration::from_secs(10))
            .await
            .expect("acquire");
        let url = handle.url().to_string();
        drop(handle);

        assert!(
            wait_for_port_closed(&url, Duration::from_secs(5)).await,
            "the idle reaper did not stop {url}"
        );

        // Reaping must not poison the key: the next acquire spawns a new
        // server and the pool remains usable.
        let again = pool
            .acquire(fake.binary(), &cwd, Duration::from_secs(10))
            .await
            .expect("re-acquire after idle shutdown");
        assert!(
            port_is_open(again.url()).await,
            "the pool must spawn a new server after a reap"
        );
        drop(again);
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn managed_server_pool_shutdown_stops_every_server() {
        let _guard = POOL_TEST_LOCK.lock().await;
        let Some(fake) = FakeOpencode::new() else {
            return;
        };
        let pool = Arc::new(ManagedServerPool::new(Duration::from_secs(30)));

        let first = pool
            .acquire(fake.binary(), &fake.cwd_a(), Duration::from_secs(10))
            .await
            .expect("workspace a");
        let second = pool
            .acquire(fake.binary(), &fake.cwd_b(), Duration::from_secs(10))
            .await
            .expect("workspace b");
        let (url_a, url_b) = (first.url().to_string(), second.url().to_string());
        assert_ne!(
            url_a, url_b,
            "different workspaces must get different servers"
        );

        pool.shutdown().await;
        assert!(
            wait_for_port_closed(&url_a, Duration::from_secs(5)).await,
            "server for workspace a survived shutdown"
        );
        assert!(
            wait_for_port_closed(&url_b, Duration::from_secs(5)).await,
            "server for workspace b survived shutdown"
        );
        drop(first);
        drop(second);

        // Idempotent.
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn managed_server_pool_recovers_from_a_failed_spawn() {
        let _guard = POOL_TEST_LOCK.lock().await;
        let pool = Arc::new(ManagedServerPool::new(Duration::from_secs(30)));
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing-opencode");

        let error = match pool.acquire(&missing, "", Duration::from_millis(200)).await {
            Ok(_) => panic!("a missing binary must not spawn"),
            Err(error) => error,
        };
        assert!(matches!(error, AgentError::Process(_)), "{error}");

        // The failed key must not poison the pool.
        let Some(fake) = FakeOpencode::new() else {
            return;
        };
        let handle = pool
            .acquire(fake.binary(), &fake.cwd_a(), Duration::from_secs(10))
            .await
            .expect("the pool must still spawn a valid server");
        drop(handle);
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn configured_url_bypasses_the_pool() {
        let mut settings = BackendSettings::for_vendor(AgentVendor::Opencode);
        settings.url = "http://127.0.0.1:65535".to_string();
        settings.auto_start = false;

        let (url, server) = resolve_server(&settings, "")
            .await
            .expect("a configured URL needs no spawn");
        assert_eq!(url, "http://127.0.0.1:65535");
        assert!(
            server.is_none(),
            "a configured URL must not acquire a pooled server"
        );
    }

    #[tokio::test]
    async fn managed_server_startup_timeout_kills_the_process_tree() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(windows)]
        let script = {
            let path = dir.path().join("slow-opencode.cmd");
            std::fs::write(&path, "@ping -n 10 127.0.0.1 >nul\r\n").expect("script");
            path
        };
        #[cfg(unix)]
        let script = {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.path().join("slow-opencode.sh");
            std::fs::write(&path, "#!/bin/sh\nsleep 10\n").expect("script");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            path
        };

        let error =
            match ManagedOpencodeServer::spawn(&script, "", Duration::from_millis(300)).await {
                Ok(_) => panic!("a server that never listens must time out"),
                Err(error) => error,
            };
        assert!(matches!(error, AgentError::Timeout(_)), "{error}");
    }

    #[test]
    fn delegated_turn_count_uses_step_finish_parts() {
        let messages: Vec<MessageWithParts> = serde_json::from_value(serde_json::json!([
            {
                "info": {
                    "id": "msg_1", "sessionID": "ses_1", "role": "assistant",
                    "time": { "created": 1, "completed": 2 },
                    "parentID": "msg_0", "modelID": "m", "providerID": "p",
                    "mode": "build", "agent": "build",
                    "path": { "cwd": "/tmp", "root": "/" },
                    "cost": 0.0, "tokens": { "input": 1, "output": 1, "reasoning": 0, "cache": { "read": 0, "write": 0 } }
                },
                "parts": [
                    { "id": "p1", "messageID": "msg_1", "sessionID": "ses_1", "type": "step-finish", "reason": "tool-calls", "cost": 0.0,
                      "tokens": { "input": 1, "output": 1, "reasoning": 0, "cache": { "read": 0, "write": 0 } } },
                    { "id": "p2", "messageID": "msg_1", "sessionID": "ses_1", "type": "step-finish", "reason": "stop", "cost": 0.0,
                      "tokens": { "input": 1, "output": 1, "reasoning": 0, "cache": { "read": 0, "write": 0 } } }
                ]
            }
        ]))
        .expect("fixture");
        let refs: Vec<&MessageWithParts> = messages.iter().collect();
        assert_eq!(count_turns(&refs), 2);
    }
}
