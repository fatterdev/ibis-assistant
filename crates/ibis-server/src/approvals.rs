//! WQ-8 S6 — parkable approvals for delegated agent runs (contracts §7).
//!
//! The queue is process-local and keyed by `{task_id, request_id}`. It is
//! surfaced by the settings API (`GET /api/v1/settings/approvals`,
//! `POST /api/v1/settings/approvals/respond`) which is loopback-only, so an
//! approval can never arrive from a remote peer.
//!
//! Semantics:
//! - `ask` parks one request per delegated turn and waits for a response;
//!   a request that is not answered before its deadline is denied.
//! - `deny_all` / `read_only` reject synchronously, before the action.
//! - `allow` is ungated (the sandbox flag still applies at the vendor layer).
//!
//! [`audit_tool_events`] is the defense-in-depth check after a turn: the
//! vendor SDK enforces the policy it was given, but a session that reports a
//! tool action outside the policy fails the task instead of being trusted.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ibis_agents::Permission;
use ibis_settings::ApprovalRequestView;
use tokio::sync::oneshot;

/// Default approval deadline. A parked request that nobody answers is denied
/// after this window (spec §4.4: "timeout -> deny").
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 120;

/// One parked request as stored in the queue.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequest {
    pub task_id: String,
    pub request_id: String,
    pub backend: String,
    /// `agent_turn` for the coarse delegated-run gate, or a vendor tool name.
    pub tool: String,
    pub args_summary: String,
    /// WQ-8 A7: vendor-reported usage accumulated by the run before this turn.
    pub usage_input_tokens: u64,
    pub usage_output_tokens: u64,
    pub usage_total_tokens: u64,
    /// Reported cost in USD; `None` when the vendor exposes no cost.
    pub cost_usd: Option<f64>,
}

/// Vendor-reported usage snapshot attached to a parked approval (WQ-8 A7).
/// Defaults are honest zeros/`None`: the queue never estimates usage.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ApprovalUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd: Option<f64>,
}

impl ApprovalUsage {
    /// Builds the snapshot from reported token counts (`total` is saturating).
    pub fn from_tokens(input_tokens: u64, output_tokens: u64) -> Self {
        ApprovalUsage {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens.saturating_add(output_tokens),
            cost_usd: None,
        }
    }
}

/// What happened to a parked request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    Allowed,
    Denied,
    /// The deadline elapsed: the request is denied.
    TimedOut,
    /// The task was cancelled while the request was parked.
    Cancelled,
}

struct PendingApproval {
    request: ApprovalRequest,
    created_at_ms: u64,
    deadline: Instant,
    deadline_ms: u64,
    sender: Option<oneshot::Sender<bool>>,
}

/// The loopback approval queue. Cheap to clone through `Arc`; every method is
/// synchronous (the waiter is the only async part).
pub struct ApprovalsQueue {
    timeout: Duration,
    pending: Mutex<HashMap<(String, String), PendingApproval>>,
}

impl ApprovalsQueue {
    pub fn new(timeout: Duration) -> Arc<Self> {
        Arc::new(ApprovalsQueue {
            timeout: timeout.max(Duration::from_millis(1)),
            pending: Mutex::new(HashMap::new()),
        })
    }

    pub fn with_default_timeout() -> Arc<Self> {
        Self::new(Duration::from_secs(DEFAULT_APPROVAL_TIMEOUT_SECS))
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Parks `request` and waits for a response or the deadline.
    pub async fn request(&self, request: ApprovalRequest) -> ApprovalDecision {
        let key = (request.task_id.clone(), request.request_id.clone());
        let (tx, rx) = oneshot::channel();
        let now = Instant::now();
        let created_at_ms = unix_ms();
        {
            let mut pending = self.pending.lock().expect("approvals queue");
            pending.insert(
                key.clone(),
                PendingApproval {
                    request,
                    created_at_ms,
                    deadline: now + self.timeout,
                    deadline_ms: created_at_ms.saturating_add(self.timeout.as_millis() as u64),
                    sender: Some(tx),
                },
            );
        }
        let outcome = tokio::time::timeout(self.timeout, rx).await;
        // A responder removes the entry; this covers the timeout/abort paths.
        self.pending.lock().expect("approvals queue").remove(&key);
        match outcome {
            Ok(Ok(true)) => ApprovalDecision::Allowed,
            Ok(Ok(false)) => ApprovalDecision::Denied,
            // The sender was dropped (queue cancelled/shutdown).
            Ok(Err(_)) => ApprovalDecision::Cancelled,
            Err(_) => ApprovalDecision::TimedOut,
        }
    }

    /// Pending requests, oldest first. Expired entries are swept (their
    /// waiters resolve as denied).
    pub fn list(&self) -> Vec<ApprovalRequestView> {
        self.expire();
        let pending = self.pending.lock().expect("approvals queue");
        let now_ms = unix_ms();
        let mut views: Vec<ApprovalRequestView> = pending
            .values()
            .map(|entry| ApprovalRequestView {
                task_id: entry.request.task_id.clone(),
                request_id: entry.request.request_id.clone(),
                backend: entry.request.backend.clone(),
                tool: entry.request.tool.clone(),
                args_summary: entry.request.args_summary.clone(),
                created_at_ms: entry.created_at_ms,
                expires_in_ms: entry.deadline_ms.saturating_sub(now_ms),
                usage_input_tokens: entry.request.usage_input_tokens,
                usage_output_tokens: entry.request.usage_output_tokens,
                usage_total_tokens: entry.request.usage_total_tokens,
                cost_usd: entry.request.cost_usd,
            })
            .collect();
        views.sort_by_key(|view| (view.created_at_ms, view.request_id.clone()));
        views
    }

    /// Resolves one parked request. `false` when it is unknown/expired.
    pub fn respond(&self, task_id: &str, request_id: &str, allow: bool) -> bool {
        let key = (task_id.trim().to_string(), request_id.trim().to_string());
        let entry = self.pending.lock().expect("approvals queue").remove(&key);
        match entry.and_then(|mut entry| entry.sender.take()) {
            Some(sender) => sender.send(allow).is_ok(),
            None => false,
        }
    }

    /// Sweeps requests past their deadline; returns how many were denied.
    pub fn expire(&self) -> usize {
        let now = Instant::now();
        let expired: Vec<(String, String)> = {
            let pending = self.pending.lock().expect("approvals queue");
            pending
                .iter()
                .filter(|(_, entry)| entry.deadline <= now)
                .map(|(key, _)| key.clone())
                .collect()
        };
        self.deny_keys(&expired)
    }

    /// Denies every pending request belonging to a cancelled task.
    pub fn cancel_task(&self, task_id: &str) -> usize {
        let keys: Vec<(String, String)> = {
            let pending = self.pending.lock().expect("approvals queue");
            pending
                .keys()
                .filter(|(task, _)| task == task_id)
                .cloned()
                .collect()
        };
        self.deny_keys(&keys)
    }

    /// Number of pending requests for one task (expired entries swept).
    pub fn pending_for_task(&self, task_id: &str) -> usize {
        self.expire();
        self.pending
            .lock()
            .expect("approvals queue")
            .keys()
            .filter(|(task, _)| task == task_id)
            .count()
    }

    fn deny_keys(&self, keys: &[(String, String)]) -> usize {
        if keys.is_empty() {
            return 0;
        }
        let mut senders = Vec::with_capacity(keys.len());
        {
            let mut pending = self.pending.lock().expect("approvals queue");
            for key in keys {
                if let Some(mut entry) = pending.remove(key) {
                    if let Some(sender) = entry.sender.take() {
                        senders.push(sender);
                    }
                }
            }
        }
        let mut denied = 0;
        for sender in senders {
            if sender.send(false).is_ok() {
                denied += 1;
            }
        }
        denied
    }
}

impl ibis_settings::ApprovalService for ApprovalsQueue {
    fn pending(&self) -> Vec<ApprovalRequestView> {
        self.list()
    }

    fn respond(&self, task_id: &str, request_id: &str, allow: bool) -> bool {
        ApprovalsQueue::respond(self, task_id, request_id, allow)
    }
}

/// Process-wide queue shared by the task runner and the settings API. The
/// queue is empty until a delegated run parks a request, so a single instance
/// is safe for every runtime lane.
pub fn global() -> Arc<ApprovalsQueue> {
    static QUEUE: OnceLock<Arc<ApprovalsQueue>> = OnceLock::new();
    QUEUE
        .get_or_init(ApprovalsQueue::with_default_timeout)
        .clone()
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Read/write classification for a vendor tool event (`read(src/lib.rs)`,
/// `bash: echo hi`, ...). Unknown tools are writes: the policy is
/// conservative by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolClass {
    Read,
    Write,
}

/// Tool names/prefixes treated as read-only. The list is intentionally broad
/// for the common vendor vocabularies; anything absent is a write.
pub const READ_TOOL_NAMES: &[&str] = &[
    "read",
    "read_file",
    "view",
    "view_file",
    "open",
    "cat",
    "list",
    "list_dir",
    "list_files",
    "ls",
    "dir",
    "glob",
    "grep",
    "rg",
    "search",
    "find",
    "find_files",
    "query",
    "fetch",
    "webfetch",
    "web_fetch",
    "websearch",
    "web_search",
    "get",
    "stat",
    "head",
    "tail",
    "diff",
    "status",
    "show",
    "inspect",
    "tree",
    "wc",
    "file",
    "git_status",
    "git_diff",
    "git_log",
    "memory_search",
];

/// Classifies one tool event. The leading identifier (before `(`, `:`, `/`,
/// whitespace or an underscore-prefixed suffix) is matched case-insensitively.
pub fn classify_tool(event: &str) -> ToolClass {
    let trimmed = event.trim();
    let name: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect::<String>()
        .to_ascii_lowercase();
    if name.is_empty() {
        return ToolClass::Write;
    }
    let mut candidates = vec![name.as_str()];
    if let Some((prefix, _)) = name.split_once('_') {
        candidates.push(prefix);
    }
    for candidate in candidates {
        if READ_TOOL_NAMES.contains(&candidate) {
            return ToolClass::Read;
        }
    }
    ToolClass::Write
}

/// Defense in depth after a turn: a session that reports a tool action outside
/// the requested policy is a policy violation, never a silent success.
pub fn audit_tool_events(permission: Permission, tool_events: &[String]) -> Result<(), String> {
    match permission {
        Permission::DenyAll => {
            if tool_events.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "policy violation: permission=deny_all but the session reported {} tool \
                     action(s): {}",
                    tool_events.len(),
                    bounded_summary(tool_events)
                ))
            }
        }
        Permission::ReadOnly => {
            let writes: Vec<&String> = tool_events
                .iter()
                .filter(|event| classify_tool(event) == ToolClass::Write)
                .collect();
            if writes.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "policy violation: permission=read_only but the session reported {} write \
                     action(s): {}",
                    writes.len(),
                    writes
                        .iter()
                        .map(|event| event.as_str())
                        .collect::<Vec<_>>()
                        .join("; ")
                ))
            }
        }
        Permission::Ask | Permission::Allow => Ok(()),
    }
}

fn bounded_summary(events: &[String]) -> String {
    const MAX_EVENTS: usize = 5;
    let mut parts: Vec<&str> = events
        .iter()
        .take(MAX_EVENTS)
        .map(|event| event.as_str())
        .collect();
    if events.len() > MAX_EVENTS {
        parts.push("…");
    }
    parts.join("; ")
}

/// Why a policy gate rejected an action.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PolicyError {
    #[error("{0}")]
    Denied(String),
    #[error("approval timed out after {secs}s and was denied")]
    ApprovalTimeout { secs: u64 },
    #[error("task cancelled while waiting for approval")]
    Cancelled,
}

/// The pre-action gate for delegated runs. One gate instance belongs to one
/// task and is cheap to clone (`Arc`-backed queue + counter).
#[derive(Clone)]
pub struct PolicyGate {
    permission: Permission,
    task_id: String,
    backend: String,
    approvals: Arc<ApprovalsQueue>,
    counter: Arc<AtomicU64>,
    /// WQ-8 A7: usage accumulated by the run before this turn, surfaced on the
    /// Approvals card. Defaults to honest zeros.
    usage: ApprovalUsage,
}

impl PolicyGate {
    pub fn new(
        permission: Permission,
        task_id: impl Into<String>,
        backend: impl Into<String>,
        approvals: Arc<ApprovalsQueue>,
    ) -> Self {
        PolicyGate {
            permission,
            task_id: task_id.into(),
            backend: backend.into(),
            approvals,
            counter: Arc::new(AtomicU64::new(1)),
            usage: ApprovalUsage::default(),
        }
    }

    /// Attaches the run's usage snapshot to every request this gate parks.
    pub fn with_usage(mut self, usage: ApprovalUsage) -> Self {
        self.usage = usage;
        self
    }

    pub fn permission(&self) -> Permission {
        self.permission
    }

    /// Gate for one delegated turn. With `ask` the operator must approve the
    /// turn before the vendor session is allowed to act (and therefore before
    /// any tool inside it can run). `deny_all`/`read_only` are enforced by the
    /// vendor permission mode plus the post-turn audit, so the turn itself is
    /// not a tool action and is not classified.
    pub async fn authorize_turn(&self, prompt: &str) -> Result<(), PolicyError> {
        match self.permission {
            Permission::Ask => self.authorize("agent_turn", &prompt_excerpt(prompt)).await,
            _ => Ok(()),
        }
    }

    /// Gate for one concrete tool action (used by adapters that expose a
    /// per-tool callback, and by the test double that simulates one).
    pub async fn authorize_tool(&self, tool: &str, args_summary: &str) -> Result<(), PolicyError> {
        self.authorize(tool, args_summary).await
    }

    async fn authorize(&self, tool: &str, args_summary: &str) -> Result<(), PolicyError> {
        match self.permission {
            Permission::DenyAll => Err(PolicyError::Denied(format!(
                "policy `deny_all` denies tool `{tool}` for task `{}`",
                self.task_id
            ))),
            Permission::ReadOnly => {
                if classify_tool(tool) == ToolClass::Write {
                    Err(PolicyError::Denied(format!(
                        "policy `read_only` allows read tools only; `{tool}` is a write action \
                         (task `{}`)",
                        self.task_id
                    )))
                } else {
                    Ok(())
                }
            }
            Permission::Allow => Ok(()),
            Permission::Ask => {
                let request_id = format!(
                    "{}-{}",
                    self.task_id,
                    self.counter.fetch_add(1, Ordering::Relaxed)
                );
                let request = ApprovalRequest {
                    task_id: self.task_id.clone(),
                    request_id,
                    backend: self.backend.clone(),
                    tool: tool.to_string(),
                    args_summary: args_summary.to_string(),
                    usage_input_tokens: self.usage.input_tokens,
                    usage_output_tokens: self.usage.output_tokens,
                    usage_total_tokens: self.usage.total_tokens,
                    cost_usd: self.usage.cost_usd,
                };
                match self.approvals.request(request).await {
                    ApprovalDecision::Allowed => Ok(()),
                    ApprovalDecision::Denied => Err(PolicyError::Denied(format!(
                        "the operator denied `{tool}` for task `{}` in the Approvals queue",
                        self.task_id
                    ))),
                    ApprovalDecision::TimedOut => Err(PolicyError::ApprovalTimeout {
                        secs: self.approvals.timeout().as_secs(),
                    }),
                    ApprovalDecision::Cancelled => Err(PolicyError::Cancelled),
                }
            }
        }
    }
}

fn prompt_excerpt(prompt: &str) -> String {
    const MAX_CHARS: usize = 160;
    let mut excerpt: String = prompt.trim().chars().take(MAX_CHARS).collect();
    if prompt.trim().chars().count() > MAX_CHARS {
        excerpt.push('…');
    }
    excerpt
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(task: &str, id: &str) -> ApprovalRequest {
        ApprovalRequest {
            task_id: task.into(),
            request_id: id.into(),
            backend: "opencode".into(),
            tool: "bash".into(),
            args_summary: "echo hi".into(),
            usage_input_tokens: 0,
            usage_output_tokens: 0,
            usage_total_tokens: 0,
            cost_usd: None,
        }
    }

    #[test]
    fn tool_classification_is_conservative() {
        for read in [
            "read(src/lib.rs)",
            "grep: TODO",
            "list_dir .",
            "git_status",
            "view_file",
            "memory_search(query)",
            "webfetch(https://example.com)",
            "websearch(query)",
        ] {
            assert_eq!(classify_tool(read), ToolClass::Read, "{read}");
        }
        for write in [
            "bash(echo hi)",
            "write(src/lib.rs)",
            "edit(src/lib.rs)",
            "apply_patch",
            "unknown_tool",
            "rm -rf build",
            "",
        ] {
            assert_eq!(classify_tool(write), ToolClass::Write, "{write}");
        }
    }

    #[test]
    fn audit_matrix() {
        let read = vec!["read(src/lib.rs)".to_string()];
        let write = vec!["bash(echo hi)".to_string()];
        assert!(audit_tool_events(Permission::DenyAll, &[]).is_ok());
        assert!(audit_tool_events(Permission::DenyAll, &read).is_err());
        assert!(audit_tool_events(Permission::ReadOnly, &read).is_ok());
        assert!(audit_tool_events(Permission::ReadOnly, &write).is_err());
        assert!(audit_tool_events(Permission::Ask, &write).is_ok());
        assert!(audit_tool_events(Permission::Allow, &write).is_ok());
    }

    #[tokio::test]
    async fn respond_allows_and_denies() {
        let queue = ApprovalsQueue::new(Duration::from_secs(30));
        let allowed = {
            let queue = queue.clone();
            tokio::spawn(async move { queue.request(request("t1", "r1")).await })
        };
        // Wait until the request is parked.
        for _ in 0..100 {
            if !queue.list().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(queue.list().len(), 1);
        assert!(queue.respond("t1", "r1", true));
        assert_eq!(allowed.await.unwrap(), ApprovalDecision::Allowed);
        assert!(queue.list().is_empty());

        let denied = {
            let queue = queue.clone();
            tokio::spawn(async move { queue.request(request("t2", "r2")).await })
        };
        for _ in 0..100 {
            if !queue.list().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(queue.respond("t2", "r2", false));
        assert_eq!(denied.await.unwrap(), ApprovalDecision::Denied);
        // Unknown requests are not acknowledged.
        assert!(!queue.respond("t2", "r2", true));
    }

    #[tokio::test]
    async fn timeout_denies_and_sweeps() {
        let queue = ApprovalsQueue::new(Duration::from_millis(30));
        let decision = queue.request(request("t1", "r1")).await;
        assert_eq!(decision, ApprovalDecision::TimedOut);
        assert!(queue.list().is_empty(), "the expired entry is swept");
    }

    #[tokio::test]
    async fn cancel_task_releases_waiters() {
        let queue = ApprovalsQueue::new(Duration::from_secs(30));
        let waiter = {
            let queue = queue.clone();
            tokio::spawn(async move { queue.request(request("t1", "r1")).await })
        };
        for _ in 0..100 {
            if !queue.list().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(queue.pending_for_task("t1"), 1);
        assert_eq!(queue.cancel_task("t1"), 1);
        assert_eq!(waiter.await.unwrap(), ApprovalDecision::Denied);
        assert_eq!(queue.pending_for_task("t1"), 0);
    }

    #[tokio::test]
    async fn policy_gate_matrix() {
        let queue = ApprovalsQueue::new(Duration::from_secs(30));
        let deny = PolicyGate::new(Permission::DenyAll, "t", "opencode", queue.clone());
        assert!(deny.authorize_tool("read(x)", "").await.is_err());

        let read_only = PolicyGate::new(Permission::ReadOnly, "t", "opencode", queue.clone());
        assert!(read_only.authorize_tool("read(x)", "").await.is_ok());
        assert!(read_only.authorize_tool("bash(x)", "").await.is_err());

        let allow = PolicyGate::new(Permission::Allow, "t", "opencode", queue.clone());
        assert!(allow.authorize_tool("bash(x)", "").await.is_ok());

        // `ask` parks and waits; the operator allows here.
        let ask = PolicyGate::new(Permission::Ask, "task-ask", "opencode", queue.clone());
        let gate = {
            let ask = ask.clone();
            tokio::spawn(async move { ask.authorize_tool("bash", "echo hi").await })
        };
        for _ in 0..100 {
            if !queue.list().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        let pending = queue.list();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].task_id, "task-ask");
        assert_eq!(pending[0].tool, "bash");
        assert!(queue.respond(&pending[0].task_id, &pending[0].request_id, true));
        assert_eq!(gate.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn policy_gate_usage_reaches_the_view() {
        let queue = ApprovalsQueue::new(Duration::from_secs(30));
        let ask = PolicyGate::new(Permission::Ask, "task-usage", "codex", queue.clone())
            .with_usage(ApprovalUsage::from_tokens(120, 30));
        let gate = {
            let ask = ask.clone();
            tokio::spawn(async move { ask.authorize_turn("do the thing").await })
        };
        for _ in 0..100 {
            if !queue.list().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        let pending = queue.list();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].usage_input_tokens, 120);
        assert_eq!(pending[0].usage_output_tokens, 30);
        assert_eq!(pending[0].usage_total_tokens, 150);
        assert_eq!(pending[0].cost_usd, None);
        assert!(queue.respond("task-usage", &pending[0].request_id, true));
        assert_eq!(gate.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn policy_gate_ask_timeout_denies() {
        let queue = ApprovalsQueue::new(Duration::from_millis(20));
        let ask = PolicyGate::new(Permission::Ask, "t", "opencode", queue);
        let error = ask.authorize_turn("do the thing").await.unwrap_err();
        assert!(matches!(error, PolicyError::ApprovalTimeout { .. }));
    }

    #[tokio::test]
    async fn approval_service_trait_delegates() {
        use ibis_settings::ApprovalService as _;
        let queue = ApprovalsQueue::new(Duration::from_secs(30));
        let waiter = {
            let queue = queue.clone();
            tokio::spawn(async move { queue.request(request("t1", "r1")).await })
        };
        for _ in 0..100 {
            if !queue.pending().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        let pending = queue.pending();
        assert_eq!(pending.len(), 1);
        assert!(queue.respond("t1", "r1", true));
        assert_eq!(waiter.await.unwrap(), ApprovalDecision::Allowed);
    }

    #[test]
    fn global_queue_is_shared() {
        let a = global();
        let b = global();
        assert!(Arc::ptr_eq(&a, &b));
        // The default deadline is the documented 120s.
        assert_eq!(
            a.timeout(),
            Duration::from_secs(DEFAULT_APPROVAL_TIMEOUT_SECS)
        );
    }
}
