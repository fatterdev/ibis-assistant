//! WQ-8 S6 — delegated agent runs as E16 tasks.
//!
//! The task envelope (lease/heartbeat/retry/events) lives in [`crate::tasks`];
//! this module owns the pass that turns one claimed `agent_run` task into one
//! vendor session turn:
//!
//! 1. validate the snapshotted parameters against the live backend settings
//!    (the same validation runs before the task is created, so a bad request
//!    fails fast and a resumed row is re-checked);
//! 2. gate the turn through [`PolicyGate`] (`ask` parks in the Approvals
//!    queue; `deny_all`/`read_only` reject before the session starts);
//! 3. start the vendor session with the requested permission and sandbox;
//! 4. run the turn under the timeout and the cancel token;
//! 5. audit the reported tool events against the policy (defense in depth);
//! 6. persist `{backend, session_id, turn}` plus the vendor-reported usage.
//!
//! No number is invented: `usage` is `None` when the vendor reports none.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ibis_agents::{
    AgentError, AgentRegistry, AgentSession, AgentVendor, Permission, SessionOutcome,
    SessionRequest, UsageInfo,
};
use ibis_core::config::Config;
use ibis_optimization::tasks::{
    AgentCheckpoint, AgentRunParams, AgentUsageRecord, PassCheckpoint, TaskParams,
    AGENT_TOOL_EVENTS_KEPT, TASK_CANCELLED_PREFIX,
};
use tokio_util::sync::CancellationToken;

use crate::approvals::{audit_tool_events, ApprovalUsage, ApprovalsQueue, PolicyGate};
use crate::tasks::TaskPass;

/// How long a final answer tail is kept in the checkpoint (observability).
const LAST_TEXT_LIMIT: usize = 2048;
/// Upper bound on a delegated-run timeout (one day).
pub const MAX_TIMEOUT_SECS: u64 = 86_400;
/// Upper bound on a delegated-run turn budget.
pub const MAX_TURNS: u32 = 1_000;

/// The parsed/validated form of one `agent_run` request.
#[derive(Debug, Clone)]
pub struct AgentRunSpec {
    pub params: AgentRunParams,
    pub vendor: AgentVendor,
    pub permission: Permission,
}

/// Maps a config backend key (`claude`, `codex`, `opencode`, ...) to a vendor.
pub fn vendor_for_key(key: &str) -> Option<AgentVendor> {
    let key = key.trim();
    AgentVendor::all()
        .into_iter()
        .find(|vendor| vendor.key() == key)
}

/// Parses a policy string; empty means "use the backend's delegation policy".
pub fn parse_permission(value: &str) -> Result<Permission, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "deny_all" => Ok(Permission::DenyAll),
        "read_only" => Ok(Permission::ReadOnly),
        "ask" => Ok(Permission::Ask),
        "allow" => Ok(Permission::Allow),
        other => Err(format!(
            "invalid permission `{other}`; expected deny_all | read_only | ask | allow"
        )),
    }
}

/// The backend settings key a user may pass as `backend`. `claude_code` is the
/// endpoint kind name, not a backend key, but accepting it is harmless and
/// actionable.
fn canonical_backend_key(key: &str) -> &str {
    let key = key.trim();
    if key == "claude_code" {
        "claude"
    } else {
        key
    }
}

/// Validates and normalizes an `agent_run` request against the live config.
/// Called by the tool (fail fast) and again by the pass (resume re-check).
pub fn normalize_agent_params(
    cfg: &Config,
    mut params: AgentRunParams,
) -> Result<AgentRunSpec, String> {
    let key = canonical_backend_key(&params.backend);
    if key.is_empty() {
        return Err(
            "`backend` is required; one of claude | codex | opencode | muse | antigravity | pi"
                .to_string(),
        );
    }
    let backend = cfg
        .ai
        .effective_agent_backends()
        .get(key)
        .cloned()
        .ok_or_else(|| {
            format!(
                "unknown agent backend `{}`; configure one of claude | codex | opencode | muse | \
                 antigravity | pi in Settings > Agents",
                params.backend
            )
        })?;
    let vendor = vendor_for_key(key).ok_or_else(|| {
        format!(
            "unknown agent backend `{key}`; configure one of claude | codex | opencode | muse | \
             antigravity | pi in Settings > Agents"
        )
    })?;
    if !backend.enabled {
        return Err(format!(
            "agent backend `{key}` is disabled; enable it in Settings > Agents \
             (ai.agent_backends.{key}.enabled=true) before starting a delegated run"
        ));
    }
    if !backend.delegation.enabled {
        return Err(format!(
            "delegated runs are disabled for `{key}`; enable \
             ai.agent_backends.{key}.delegation.enabled=true in Settings > Agents"
        ));
    }
    if params.prompt.trim().is_empty() {
        return Err("`prompt` is required and must not be empty".to_string());
    }
    let permission = if params.permission.trim().is_empty() {
        parse_permission(&backend.permissions.delegation)?
    } else {
        parse_permission(&params.permission)?
    };
    if vendor == AgentVendor::Pi {
        if !params.sandbox {
            return Err(
                "pi has no tool-approval gate; delegated runs require sandbox=true".to_string(),
            );
        }
        if permission == Permission::Ask {
            return Err(
                "pi has no approval gate, so `ask` cannot be enforced; use deny_all or read_only \
                 with sandbox=true, or choose another backend"
                    .to_string(),
            );
        }
    }

    let cwd = if !params.cwd.trim().is_empty() {
        params.cwd.trim().to_string()
    } else {
        params.repository.trim().to_string()
    };
    if cwd.is_empty() {
        return Err(
            "`cwd` (or `repository`) is required: the agent runs inside a repository directory"
                .to_string(),
        );
    }
    let cwd_path = std::path::Path::new(&cwd);
    if !cwd_path.is_dir() {
        return Err(format!(
            "`cwd` `{cwd}` is not an existing directory; pass the repository root"
        ));
    }
    let canonical = std::fs::canonicalize(cwd_path)
        .map(|path| path.display().to_string())
        .unwrap_or(cwd);

    if params.max_turns == 0 {
        params.max_turns = backend.delegation.max_turns.max(2);
    }
    if params.max_turns < 2 {
        return Err(
            "delegated runs need max_turns >= 2; use a reasoning endpoint for a single turn"
                .to_string(),
        );
    }
    if params.max_turns > MAX_TURNS {
        return Err(format!(
            "max_turns {} is above the supported maximum of {MAX_TURNS}",
            params.max_turns
        ));
    }
    if params.timeout_secs == 0 {
        params.timeout_secs = backend.delegation.timeout_secs.max(1);
    }
    if params.timeout_secs > MAX_TIMEOUT_SECS {
        return Err(format!(
            "timeout_secs {} is above the supported maximum of {MAX_TIMEOUT_SECS}",
            params.timeout_secs
        ));
    }
    if params.budget_tokens == Some(0) {
        return Err("budget_tokens must be greater than zero when set".to_string());
    }
    if let Some(fork) = &params.fork_from {
        if fork.trim().is_empty() {
            return Err("fork_from must not be empty when set".to_string());
        }
    }

    params.backend = key.to_string();
    params.permission = permission.as_str().to_string();
    params.cwd = canonical;
    if params.repository.trim().is_empty() {
        params.repository = params.cwd.clone();
    }
    Ok(AgentRunSpec {
        params,
        vendor,
        permission,
    })
}

/// Builds the vendor registry for one run. A fresh registry per task is cheap
/// (six thin adapters) and keeps the run independent from later settings
/// swaps.
pub fn registry_from_config(cfg: &Config) -> Arc<AgentRegistry> {
    Arc::new(AgentRegistry::from_settings(
        &ibis_settings::engine::agent_settings_map(&cfg.ai),
    ))
}

/// Cancellation registry for running delegated sessions. `tasks/cancel` uses
/// it to signal the run loop, which aborts the vendor session exactly once.
pub struct AgentRunControl {
    entries: Mutex<HashMap<String, CancellationToken>>,
}

impl AgentRunControl {
    pub fn new() -> Arc<Self> {
        Arc::new(AgentRunControl {
            entries: Mutex::new(HashMap::new()),
        })
    }

    /// Returns the task's cancel token, creating the entry on first use.
    pub fn ensure(&self, task_id: &str) -> CancellationToken {
        let mut entries = self.entries.lock().expect("agent control");
        if let Some(token) = entries.get(task_id) {
            return token.clone();
        }
        let token = CancellationToken::new();
        entries.insert(task_id.to_string(), token.clone());
        token
    }

    pub fn token(&self, task_id: &str) -> Option<CancellationToken> {
        self.entries
            .lock()
            .expect("agent control")
            .get(task_id)
            .cloned()
    }

    pub fn is_cancelled(&self, task_id: &str) -> bool {
        self.token(task_id)
            .map(|token| token.is_cancelled())
            .unwrap_or(false)
    }

    /// Forgets the task; the token stays cancelled if it was.
    pub fn release(&self, task_id: &str) {
        self.entries.lock().expect("agent control").remove(task_id);
    }

    /// Signals cancellation to the run loop. Returns `false` when this
    /// process does not own a run for `task_id`.
    pub async fn cancel(&self, task_id: &str) -> bool {
        match self.token(task_id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }
}

/// The E16 pass for one `agent_run` task.
pub struct AgentRunPass {
    task_id: String,
    cfg: Arc<Config>,
    registry: Arc<AgentRegistry>,
    approvals: Arc<ApprovalsQueue>,
    control: Arc<AgentRunControl>,
}

impl AgentRunPass {
    pub fn new(
        task_id: impl Into<String>,
        cfg: Arc<Config>,
        registry: Arc<AgentRegistry>,
        approvals: Arc<ApprovalsQueue>,
        control: Arc<AgentRunControl>,
    ) -> Self {
        AgentRunPass {
            task_id: task_id.into(),
            cfg,
            registry,
            approvals,
            control,
        }
    }
}

impl TaskPass for AgentRunPass {
    fn run<'a>(
        &'a self,
        params: &'a TaskParams,
        checkpoint: Option<&'a dyn PassCheckpoint>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let Some(agent) = params.agent.as_ref() else {
                return Err("agent_run task has no agent parameters".to_string());
            };
            let spec = normalize_agent_params(&self.cfg, agent.clone())
                .map_err(|err| format!("agent_run parameters rejected: {err}"))?;
            let prior = checkpoint
                .and_then(|checkpoint| checkpoint.agent_checkpoint())
                .unwrap_or_default();

            if prior.turn >= spec.params.max_turns {
                return Err(format!(
                    "turn budget exhausted: {} of {} turns used; raise max_turns or start a new run",
                    prior.turn, spec.params.max_turns
                ));
            }
            let used_before = prior
                .usage
                .as_ref()
                .map(AgentUsageRecord::total_tokens)
                .unwrap_or(0);
            if let Some(budget) = spec.params.budget_tokens {
                if used_before >= budget {
                    return Err(format!(
                        "token budget exhausted: {used_before} vendor-reported tokens used of \
                         {budget}; raise budget_tokens or start a new run"
                    ));
                }
            }

            let resume_from = spec
                .params
                .fork_from
                .clone()
                .or_else(|| (!prior.session_id.is_empty()).then(|| prior.session_id.clone()));
            let remaining_turns = spec.params.max_turns.saturating_sub(prior.turn).max(2);
            let request = SessionRequest {
                cwd: spec.params.cwd.clone(),
                prompt: spec.params.prompt.clone(),
                model: spec.params.model.clone(),
                permission: spec.permission,
                sandbox: spec.params.sandbox,
                max_turns: remaining_turns,
                timeout_secs: spec.params.timeout_secs,
                fork_from: resume_from,
            };

            let backend = self.registry.backend(spec.vendor.key()).ok_or_else(|| {
                format!(
                    "agent backend `{}` is not available in this runtime",
                    spec.vendor.key()
                )
            })?;

            let gate = PolicyGate::new(
                spec.permission,
                self.task_id.clone(),
                spec.vendor.key(),
                self.approvals.clone(),
            )
            // WQ-8 A7: the Approvals card shows what this run spent before the
            // turn. `cost_usd` stays `None`: AgentUsageRecord carries no price.
            .with_usage(ApprovalUsage::from_tokens(
                prior.usage.as_ref().map(|u| u.input_tokens).unwrap_or(0),
                prior.usage.as_ref().map(|u| u.output_tokens).unwrap_or(0),
            ));
            // `ask` parks the turn here: the operator approves before the
            // session is even started, so no tool inside the turn can run
            // without an answer. `deny_all`/`read_only` reject synchronously.
            gate.authorize_turn(&spec.params.prompt)
                .await
                .map_err(|err| match err {
                    crate::approvals::PolicyError::Cancelled => {
                        format!("{TASK_CANCELLED_PREFIX} {err}")
                    }
                    other => other.to_string(),
                })?;

            let cancel = self.control.ensure(&self.task_id);
            let session: Arc<dyn AgentSession> = backend
                .start_session(request)
                .await
                .map_err(|err| map_agent_error(spec.vendor, err))?
                .into();
            if cancel.is_cancelled() {
                let _ = session.abort().await;
                if let Some(checkpoint) = checkpoint {
                    checkpoint.agent_progress(cancelled_checkpoint(&spec, &prior));
                }
                return Err(format!(
                    "{TASK_CANCELLED_PREFIX} task cancelled before the agent turn started"
                ));
            }

            let timeout = Duration::from_secs(spec.params.timeout_secs.max(1));
            let outcome = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = session.abort().await;
                    if let Some(checkpoint) = checkpoint {
                        checkpoint.agent_progress(cancelled_checkpoint(&spec, &prior));
                    }
                    return Err(format!(
                        "{TASK_CANCELLED_PREFIX} task cancelled while the agent turn was running"
                    ));
                }
                result = tokio::time::timeout(timeout, session.run(&spec.params.prompt)) => {
                    match result {
                        Err(_) => {
                            let _ = session.abort().await;
                            return Err(format!(
                                "agent run timed out after {}s; the session was aborted. Raise \
                                 timeout_secs or split the task",
                                timeout.as_secs()
                            ));
                        }
                        Ok(Err(err)) => return Err(map_agent_error(spec.vendor, err)),
                        Ok(Ok(outcome)) => outcome,
                    }
                }
            };

            if let Err(violation) = audit_tool_events(spec.permission, &outcome.tool_events) {
                let _ = session.abort().await;
                return Err(violation);
            }

            let next = next_checkpoint(&spec, &prior, &outcome);
            if let Some(checkpoint) = checkpoint {
                checkpoint.agent_progress(next.clone());
            }
            if let Some(budget) = spec.params.budget_tokens {
                let used = next
                    .usage
                    .as_ref()
                    .map(AgentUsageRecord::total_tokens)
                    .unwrap_or(0);
                if used > budget {
                    return Err(format!(
                        "token budget exceeded: the vendor reported {used} tokens for a budget of \
                         {budget}; raise budget_tokens or start a new run"
                    ));
                }
            }
            tracing::info!(
                target: "agent_run_turn",
                task = %self.task_id,
                backend = spec.vendor.key(),
                turn = next.turn,
                tools = outcome.tool_events.len(),
                input_tokens = next.usage.as_ref().map(|usage| usage.input_tokens).unwrap_or(0),
                output_tokens = next.usage.as_ref().map(|usage| usage.output_tokens).unwrap_or(0),
                "agent_run_turn"
            );
            Ok(())
        })
    }
}

/// The checkpoint written when a cancel is observed: preserves the last
/// vendor session/turn/usage and flips the explicit `cancelled` marker.
fn cancelled_checkpoint(spec: &AgentRunSpec, prior: &AgentCheckpoint) -> AgentCheckpoint {
    AgentCheckpoint {
        backend: spec.vendor.key().to_string(),
        session_id: prior.session_id.clone(),
        turn: prior.turn,
        usage: prior.usage.clone(),
        tool_events: prior.tool_events.clone(),
        last_text: prior.last_text.clone(),
        cancelled: true,
    }
}

fn next_checkpoint(
    spec: &AgentRunSpec,
    prior: &AgentCheckpoint,
    outcome: &SessionOutcome,
) -> AgentCheckpoint {
    let mut usage = prior.usage.clone().unwrap_or_default();
    if let Some(reported) = &outcome.usage {
        usage.merge(&usage_record(reported));
    }
    let usage = has_usage(&usage).then_some(usage);
    let session_id = if outcome.session_id.trim().is_empty() {
        prior.session_id.clone()
    } else {
        outcome.session_id.clone()
    };
    let turns = outcome.turns.max(1);
    let mut tool_events = prior.tool_events.clone();
    tool_events.extend(outcome.tool_events.iter().cloned());
    if tool_events.len() > AGENT_TOOL_EVENTS_KEPT {
        let drop = tool_events.len() - AGENT_TOOL_EVENTS_KEPT;
        tool_events.drain(0..drop);
    }
    AgentCheckpoint {
        backend: spec.vendor.key().to_string(),
        session_id,
        turn: prior.turn.saturating_add(turns),
        usage,
        tool_events,
        last_text: truncate_chars(&outcome.text, LAST_TEXT_LIMIT),
        cancelled: false,
    }
}

fn usage_record(reported: &UsageInfo) -> AgentUsageRecord {
    AgentUsageRecord {
        requests: reported.requests,
        input_tokens: reported.input_tokens,
        output_tokens: reported.output_tokens,
        quota: reported.quota.clone(),
        detail: reported.detail.clone(),
    }
}

fn has_usage(usage: &AgentUsageRecord) -> bool {
    usage.requests > 0
        || usage.input_tokens > 0
        || usage.output_tokens > 0
        || !usage.quota.is_empty()
        || !usage.detail.is_empty()
}

fn truncate_chars(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_string();
    }
    let mut out: String = value.chars().take(limit).collect();
    out.push('…');
    out
}

/// Maps a vendor error to an actionable task failure. Never hides the cause.
pub fn map_agent_error(vendor: AgentVendor, error: AgentError) -> String {
    match error {
        AgentError::Unsupported(message) => format!(
            "agent backend `{}` cannot run a delegated session yet: {message}. The delegated-run \
             path is not wired for this vendor in this build; no action was taken",
            vendor.key()
        ),
        AgentError::Denied(message) => format!(
            "agent backend `{}` denied the session: {message}. Adjust the permission policy or the \
             backend settings",
            vendor.key()
        ),
        AgentError::Auth(message) => format!(
            "agent backend `{}` is not authenticated: {message}. Sign in from Settings > Agents",
            vendor.key()
        ),
        AgentError::NotFound(message) => format!(
            "agent backend `{}` binary/runtime not found: {message}. Install the vendor CLI or fix \
             its path in Settings > Agents",
            vendor.key()
        ),
        AgentError::Timeout(message) => format!(
            "agent backend `{}` timed out: {message}. Raise timeout_secs or retry",
            vendor.key()
        ),
        AgentError::Process(message) => format!(
            "agent backend `{}` process failed: {message}. Check the vendor CLI version and auth",
            vendor.key()
        ),
        AgentError::Protocol(message) => format!(
            "agent backend `{}` protocol error: {message}. Check the vendor CLI version",
            vendor.key()
        ),
        AgentError::Io(message) => format!("agent backend `{}` I/O error: {message}", vendor.key()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ibis_agents::testing::{FakeError, FakeRunResult, RecordingBackend};
    use ibis_core::config::{AgentBackendConfig, AgentDelegation};
    use ibis_optimization::tasks::TaskCheckpoint;

    fn enabled_config(keys: &[(&str, bool)]) -> Config {
        let mut cfg = Config::default();
        for (key, sandbox_default) in keys {
            let mut backend = AgentBackendConfig::for_key(key);
            backend.enabled = true;
            backend.delegation = AgentDelegation {
                enabled: true,
                max_turns: 8,
                timeout_secs: 30,
            };
            backend.permissions.delegation = if *sandbox_default {
                "allow".to_string()
            } else {
                "read_only".to_string()
            };
            cfg.ai.agent_backends.insert((*key).to_string(), backend);
        }
        cfg
    }

    fn params(vendor: AgentVendor, permission: &str) -> AgentRunParams {
        AgentRunParams {
            backend: vendor.key().to_string(),
            model: "test-model".to_string(),
            prompt: "do the thing".to_string(),
            cwd: std::env::temp_dir().display().to_string(),
            repository: String::new(),
            permission: permission.to_string(),
            sandbox: vendor == AgentVendor::Pi,
            max_turns: 8,
            timeout_secs: 30,
            budget_tokens: None,
            fork_from: None,
        }
    }

    fn task_params(agent: AgentRunParams) -> TaskParams {
        TaskParams {
            max_items: 0,
            max_llm_summaries: 0,
            mode: ibis_optimization::tasks::TASK_KIND_AGENT_RUN.to_string(),
            agent: Some(agent),
            momentum_acc: None,
            cluster_id: None,
            invariant_id: None,
            similarity_min: None,
            decision_subject: None,
            decision_reason: None,
            decision_policy: None,
            decision_evidence: None,
        }
    }

    struct TestCheckpoint {
        agent: Mutex<Option<AgentCheckpoint>>,
        progress: AtomicUsize,
    }

    impl TestCheckpoint {
        fn new(agent: Option<AgentCheckpoint>) -> Self {
            TestCheckpoint {
                agent: Mutex::new(agent),
                progress: AtomicUsize::new(0),
            }
        }
    }

    impl PassCheckpoint for TestCheckpoint {
        fn should_continue(&self) -> bool {
            true
        }
        fn item_done(&self, _: &str, _: &str, _: usize) {}
        fn scope_done(&self, _: &ibis_optimization::ObservationPassReport) {}
        fn remaining_summaries(&self) -> Option<usize> {
            None
        }
        fn agent_checkpoint(&self) -> Option<AgentCheckpoint> {
            self.agent.lock().unwrap().clone()
        }
        fn agent_progress(&self, checkpoint: AgentCheckpoint) {
            *self.agent.lock().unwrap() = Some(checkpoint);
            self.progress.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn pass(
        vendor: AgentVendor,
        backend: Arc<RecordingBackend>,
        approvals: Arc<ApprovalsQueue>,
        control: Arc<AgentRunControl>,
    ) -> AgentRunPass {
        let backend = backend as Arc<dyn ibis_agents::AgentBackend>;
        AgentRunPass::new(
            "task-1",
            Arc::new(enabled_config(&[(vendor.key(), false)])),
            Arc::new(AgentRegistry::with_backends(vec![backend])),
            approvals,
            control,
        )
    }

    fn outcome(usage: Option<UsageInfo>, tools: &[&str]) -> FakeRunResult {
        FakeRunResult::Ok(SessionOutcome {
            session_id: "vendor-session-1".to_string(),
            text: "the answer".to_string(),
            turns: 2,
            usage,
            tool_events: tools.iter().map(|tool| (*tool).to_string()).collect(),
        })
    }

    #[tokio::test]
    async fn runs_one_turn_and_records_vendor_usage() {
        let vendor = AgentVendor::Opencode;
        let backend = Arc::new(RecordingBackend::new(vendor));
        backend.set_run_result(outcome(
            Some(UsageInfo {
                requests: 1,
                input_tokens: 11,
                output_tokens: 7,
                quota: "free".to_string(),
                detail: "vendor".to_string(),
                // Pre-existing build unblock: A6 added the login mode.
                login_mode: String::new(),
            }),
            &[],
        ));
        let checkpoint = TestCheckpoint::new(None);
        let pass = pass(
            vendor,
            backend.clone(),
            ApprovalsQueue::new(Duration::from_secs(5)),
            AgentRunControl::new(),
        );
        pass.run(&task_params(params(vendor, "read_only")), Some(&checkpoint))
            .await
            .expect("turn");

        let request = backend.requests().pop().expect("session request");
        assert_eq!(request.permission, Permission::ReadOnly);
        assert_eq!(request.max_turns, 8);
        assert_eq!(request.fork_from, None);
        assert!(!request.sandbox);
        let stored = checkpoint
            .agent
            .lock()
            .unwrap()
            .clone()
            .expect("checkpoint");
        assert_eq!(stored.backend, "opencode");
        assert_eq!(stored.session_id, "vendor-session-1");
        assert_eq!(stored.turn, 2);
        let usage = stored.usage.expect("usage recorded");
        assert_eq!(usage.input_tokens, 11);
        assert_eq!(usage.output_tokens, 7);
        assert_eq!(usage.quota, "free");
        assert_eq!(stored.last_text, "the answer");
    }

    #[tokio::test]
    async fn missing_usage_is_not_invented() {
        let vendor = AgentVendor::Opencode;
        let backend = Arc::new(RecordingBackend::new(vendor));
        backend.set_run_result(outcome(None, &[]));
        let checkpoint = TestCheckpoint::new(None);
        let pass = pass(
            vendor,
            backend,
            ApprovalsQueue::new(Duration::from_secs(5)),
            AgentRunControl::new(),
        );
        pass.run(&task_params(params(vendor, "deny_all")), Some(&checkpoint))
            .await
            .expect("turn");
        let stored = checkpoint
            .agent
            .lock()
            .unwrap()
            .clone()
            .expect("checkpoint");
        assert!(stored.usage.is_none());
    }

    #[tokio::test]
    async fn deny_all_session_gets_no_tool_permission_and_tool_events_fail() {
        let vendor = AgentVendor::Opencode;
        let backend = Arc::new(RecordingBackend::new(vendor));
        backend.set_run_result(outcome(None, &[]));
        let pass = pass(
            vendor,
            backend.clone(),
            ApprovalsQueue::new(Duration::from_secs(5)),
            AgentRunControl::new(),
        );
        pass.run(&task_params(params(vendor, "deny_all")), None)
            .await
            .expect("a deny_all turn with zero tools is valid");
        let request = backend.requests().pop().expect("session request");
        assert_eq!(
            request.permission,
            Permission::DenyAll,
            "the vendor session must be started with the deny_all policy"
        );

        backend.set_run_result(outcome(None, &["read(src/lib.rs)"]));
        let error = pass
            .run(&task_params(params(vendor, "deny_all")), None)
            .await
            .expect_err("any tool under deny_all is a violation");
        assert!(error.contains("policy violation"), "{error}");
    }

    #[tokio::test]
    async fn policy_violation_after_the_turn_fails_the_task() {
        let vendor = AgentVendor::Opencode;
        let backend = Arc::new(RecordingBackend::new(vendor));
        backend.set_run_result(outcome(None, &["bash(echo hi)"]));
        let pass = pass(
            vendor,
            backend.clone(),
            ApprovalsQueue::new(Duration::from_secs(5)),
            AgentRunControl::new(),
        );
        let error = pass
            .run(&task_params(params(vendor, "read_only")), None)
            .await
            .expect_err("a write tool under read_only is a violation");
        assert!(error.contains("policy violation"), "{error}");
        assert!(backend.aborts.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn ask_waits_for_allow_then_runs() {
        let vendor = AgentVendor::Opencode;
        let backend = Arc::new(RecordingBackend::new(vendor));
        backend.set_run_result(outcome(None, &[]));
        let approvals = ApprovalsQueue::new(Duration::from_secs(5));
        let pass = pass(
            vendor,
            backend.clone(),
            approvals.clone(),
            AgentRunControl::new(),
        );
        let task = task_params(params(vendor, "ask"));
        let runner = {
            let pass = pass;
            tokio::spawn(async move { pass.run(&task, None).await })
        };
        let pending = loop {
            let pending = approvals.list();
            if !pending.is_empty() {
                break pending;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(pending[0].tool, "agent_turn");
        assert!(pending[0].args_summary.contains("do the thing"));
        assert!(approvals.respond(&pending[0].task_id, &pending[0].request_id, true));
        runner.await.unwrap().expect("approved turn");
        assert_eq!(backend.sessions_started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn parked_approval_carries_the_checkpoint_usage() {
        let vendor = AgentVendor::Opencode;
        let backend = Arc::new(RecordingBackend::new(vendor));
        backend.set_run_result(outcome(None, &[]));
        let approvals = ApprovalsQueue::new(Duration::from_secs(5));
        let pass = pass(
            vendor,
            backend.clone(),
            approvals.clone(),
            AgentRunControl::new(),
        );
        let task = task_params(params(vendor, "ask"));
        let checkpoint = TestCheckpoint::new(Some(AgentCheckpoint {
            backend: "opencode".to_string(),
            session_id: "prior-session".to_string(),
            turn: 1,
            usage: Some(AgentUsageRecord {
                requests: 2,
                input_tokens: 120,
                output_tokens: 30,
                ..Default::default()
            }),
            ..Default::default()
        }));
        let runner = {
            let pass = pass;
            tokio::spawn(async move { pass.run(&task, Some(&checkpoint)).await })
        };
        let pending = loop {
            let pending = approvals.list();
            if !pending.is_empty() {
                break pending;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(pending[0].usage_input_tokens, 120);
        assert_eq!(pending[0].usage_output_tokens, 30);
        assert_eq!(pending[0].usage_total_tokens, 150);
        assert_eq!(pending[0].cost_usd, None);
        assert!(approvals.respond(&pending[0].task_id, &pending[0].request_id, true));
        runner.await.unwrap().expect("approved turn");
    }

    #[tokio::test]
    async fn ask_denied_never_starts_the_session() {
        let vendor = AgentVendor::Opencode;
        let backend = Arc::new(RecordingBackend::new(vendor));
        let approvals = ApprovalsQueue::new(Duration::from_secs(5));
        let pass = pass(
            vendor,
            backend.clone(),
            approvals.clone(),
            AgentRunControl::new(),
        );
        let task = task_params(params(vendor, "ask"));
        let runner = {
            let pass = pass;
            tokio::spawn(async move { pass.run(&task, None).await })
        };
        let pending = loop {
            let pending = approvals.list();
            if !pending.is_empty() {
                break pending;
            }
            tokio::task::yield_now().await;
        };
        assert!(approvals.respond(&pending[0].task_id, &pending[0].request_id, false));
        let error = runner.await.unwrap().expect_err("denied");
        assert!(error.contains("denied"), "{error}");
        assert_eq!(backend.sessions_started.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ask_timeout_denies() {
        let vendor = AgentVendor::Opencode;
        let backend = Arc::new(RecordingBackend::new(vendor));
        let approvals = ApprovalsQueue::new(Duration::from_millis(20));
        let pass = pass(vendor, backend.clone(), approvals, AgentRunControl::new());
        let error = pass
            .run(&task_params(params(vendor, "ask")), None)
            .await
            .expect_err("timeout denies");
        assert!(error.contains("timed out"), "{error}");
        assert_eq!(backend.sessions_started.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cancel_aborts_the_running_session() {
        let vendor = AgentVendor::Opencode;
        let mut recording = RecordingBackend::new(vendor);
        recording.delay = Duration::from_secs(5);
        recording.set_run_result(outcome(None, &[]));
        let backend = Arc::new(recording);
        let control = AgentRunControl::new();
        let pass = pass(
            vendor,
            backend.clone(),
            ApprovalsQueue::new(Duration::from_secs(5)),
            control.clone(),
        );
        let task = task_params(params(vendor, "read_only"));
        let checkpoint = Arc::new(TestCheckpoint::new(None));
        let run_checkpoint = checkpoint.clone();
        let runner = {
            let pass = pass;
            tokio::spawn(async move { pass.run(&task, Some(run_checkpoint.as_ref())).await })
        };
        // Wait until the session is attached.
        for _ in 0..200 {
            if control.token("task-1").is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(control.cancel("task-1").await);
        let error = runner.await.unwrap().expect_err("cancelled");
        assert!(error.starts_with(TASK_CANCELLED_PREFIX), "{error}");
        assert_eq!(backend.aborts.load(Ordering::SeqCst), 1);
        let stored = checkpoint
            .agent
            .lock()
            .unwrap()
            .clone()
            .expect("checkpoint");
        assert!(stored.cancelled, "the checkpoint carries the cancel marker");
    }

    #[tokio::test]
    async fn timeout_aborts_the_session() {
        let vendor = AgentVendor::Opencode;
        let mut recording = RecordingBackend::new(vendor);
        recording.delay = Duration::from_secs(5);
        recording.set_run_result(outcome(None, &[]));
        let backend = Arc::new(recording);
        let pass = pass(
            vendor,
            backend.clone(),
            ApprovalsQueue::new(Duration::from_secs(5)),
            AgentRunControl::new(),
        );
        let mut agent = params(vendor, "read_only");
        agent.timeout_secs = 1;
        let error = pass
            .run(&task_params(agent), None)
            .await
            .expect_err("timeout");
        assert!(error.contains("timed out"), "{error}");
        assert_eq!(backend.aborts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn resume_uses_the_checkpoint_session_and_turn() {
        let vendor = AgentVendor::Opencode;
        let backend = Arc::new(RecordingBackend::new(vendor));
        backend.set_run_result(outcome(None, &[]));
        let checkpoint = TestCheckpoint::new(Some(AgentCheckpoint {
            backend: "opencode".to_string(),
            session_id: "prior-session".to_string(),
            turn: 3,
            ..Default::default()
        }));
        let pass = pass(
            vendor,
            backend.clone(),
            ApprovalsQueue::new(Duration::from_secs(5)),
            AgentRunControl::new(),
        );
        pass.run(&task_params(params(vendor, "read_only")), Some(&checkpoint))
            .await
            .expect("resumed turn");
        let request = backend.requests().pop().expect("request");
        assert_eq!(request.fork_from.as_deref(), Some("prior-session"));
        assert_eq!(request.max_turns, 5);
        let stored = checkpoint
            .agent
            .lock()
            .unwrap()
            .clone()
            .expect("checkpoint");
        assert_eq!(stored.turn, 5, "3 prior + 2 reported turns");
    }

    #[tokio::test]
    async fn turn_and_token_budgets_stop_before_starting() {
        let vendor = AgentVendor::Opencode;
        let backend = Arc::new(RecordingBackend::new(vendor));
        let pass = pass(
            vendor,
            backend.clone(),
            ApprovalsQueue::new(Duration::from_secs(5)),
            AgentRunControl::new(),
        );
        let checkpoint = TestCheckpoint::new(Some(AgentCheckpoint {
            backend: "opencode".to_string(),
            session_id: "s".to_string(),
            turn: 8,
            ..Default::default()
        }));
        let error = pass
            .run(&task_params(params(vendor, "read_only")), Some(&checkpoint))
            .await
            .expect_err("turn budget");
        assert!(error.contains("turn budget"), "{error}");

        let mut agent = params(vendor, "read_only");
        agent.budget_tokens = Some(10);
        let checkpoint = TestCheckpoint::new(Some(AgentCheckpoint {
            backend: "opencode".to_string(),
            session_id: "s".to_string(),
            turn: 1,
            usage: Some(AgentUsageRecord {
                input_tokens: 6,
                output_tokens: 4,
                ..Default::default()
            }),
            ..Default::default()
        }));
        let error = pass
            .run(&task_params(agent), Some(&checkpoint))
            .await
            .expect_err("token budget");
        assert!(error.contains("token budget"), "{error}");
        assert_eq!(backend.sessions_started.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn pi_requires_a_sandbox_and_rejects_ask() {
        let cfg = enabled_config(&[("pi", false)]);
        let mut agent = params(AgentVendor::Pi, "read_only");
        agent.sandbox = false;
        let error = normalize_agent_params(&cfg, agent).expect_err("sandbox");
        assert!(error.contains("sandbox=true"), "{error}");

        let mut agent = params(AgentVendor::Pi, "ask");
        agent.sandbox = true;
        let error = normalize_agent_params(&cfg, agent).expect_err("ask");
        assert!(error.contains("approval gate"), "{error}");

        let mut agent = params(AgentVendor::Pi, "deny_all");
        agent.sandbox = true;
        let spec = normalize_agent_params(&cfg, agent).expect("pi sandboxed");
        assert_eq!(spec.vendor, AgentVendor::Pi);
        assert!(spec.params.sandbox);
    }

    #[test]
    fn disabled_or_undelegated_backends_are_actionable() {
        let mut cfg = Config::default();
        let error = normalize_agent_params(&cfg, params(AgentVendor::Opencode, "read_only"))
            .expect_err("disabled");
        assert!(error.contains("disabled"), "{error}");

        let mut backend = AgentBackendConfig::for_key("opencode");
        backend.enabled = true;
        cfg.ai
            .agent_backends
            .insert("opencode".to_string(), backend);
        let error = normalize_agent_params(&cfg, params(AgentVendor::Opencode, "read_only"))
            .expect_err("delegation disabled");
        assert!(error.contains("delegation.enabled"), "{error}");
    }

    #[test]
    fn invalid_permission_and_cwd_are_rejected() {
        let cfg = enabled_config(&[("opencode", false)]);
        let mut agent = params(AgentVendor::Opencode, "write_everything");
        agent.cwd = std::env::temp_dir().display().to_string();
        let error = normalize_agent_params(&cfg, agent).expect_err("permission");
        assert!(error.contains("invalid permission"), "{error}");

        let mut agent = params(AgentVendor::Opencode, "read_only");
        agent.cwd = std::env::temp_dir()
            .join("ibis-does-not-exist-xyz")
            .display()
            .to_string();
        let error = normalize_agent_params(&cfg, agent).expect_err("cwd");
        assert!(error.contains("not an existing directory"), "{error}");
    }

    #[test]
    fn error_mapping_is_actionable() {
        let message = map_agent_error(
            AgentVendor::Opencode,
            FakeError::Unsupported.to_agent_error(AgentVendor::Opencode),
        );
        assert!(
            message.contains("cannot run a delegated session"),
            "{message}"
        );
        let message = map_agent_error(
            AgentVendor::Opencode,
            FakeError::Auth.to_agent_error(AgentVendor::Opencode),
        );
        assert!(message.contains("Settings > Agents"), "{message}");
    }

    #[tokio::test]
    async fn unsupported_vendor_fails_with_the_typed_cause() {
        let vendor = AgentVendor::Opencode;
        let backend = Arc::new(RecordingBackend::new(vendor));
        backend.set_run_result(FakeRunResult::Err(FakeError::Unsupported));
        let pass = pass(
            vendor,
            backend,
            ApprovalsQueue::new(Duration::from_secs(5)),
            AgentRunControl::new(),
        );
        let error = pass
            .run(&task_params(params(vendor, "read_only")), None)
            .await
            .expect_err("unsupported");
        assert!(error.contains("cannot run a delegated session"), "{error}");
        assert!(error.contains("no action was taken"), "{error}");
    }

    /// The checkpoint helper never grows the memory section.
    #[test]
    fn checkpoint_agent_section_round_trips() {
        let checkpoint = TaskCheckpoint {
            agent: Some(AgentCheckpoint {
                backend: "opencode".to_string(),
                session_id: "s".to_string(),
                turn: 1,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(checkpoint.to_json()["agent"]["session_id"], "s");
    }
}
