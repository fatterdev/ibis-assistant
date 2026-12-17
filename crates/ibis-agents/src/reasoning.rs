//! S5 — reasoning through a strictly constrained agent session.
//!
//! [`AgentReasoningProvider`] adapts one [`AgentBackend`] to [`AIProvider`]:
//! one prompt, one text answer, no tools. The strict profile is enforced in
//! two layers:
//!
//! 1. The vendor session is built with the most restrictive knobs its SDK
//!    exposes (per-session permission rules, disallowed tools, read-only
//!    sandboxes, no MCP servers, `max_turns = 1`).
//! 2. The provider rejects any outcome that reports executed tools while the
//!    profile is [`ToolsPolicy::DenyAll`]. A vendor that cannot guarantee the
//!    first layer is excluded here with a typed
//!    [`AgentError::Unsupported`](crate::AgentError::Unsupported), never a
//!    silent fallback.
//!
//! # Controllability findings (S5 spike, 2026-11-12)
//!
//! | Vendor | Reasoning | Evidence |
//! |---|---|---|
//! | `opencode` | yes | A per-session `permission: [{permission:"*",pattern:"*",action:"deny"}]` rule blocked both a built-in `bash` call and a configured MCP tool in a live `opencode serve` 1.19.5 session (no `tool` part; the model reported the denial). The adapter additionally disables every known tool id and re-checks the transcript. |
//! | `claude` | yes | `claude-codes` always launches `--print` (one query, then exit) and exposes `--permission-mode dontAsk`, `--disallowed-tools`, and `--strict-mcp-config`; the adapter disallows every built-in tool and passes an empty MCP config. Live verification needs a machine with Claude Code installed. |
//! | `codex` | yes | The app-server thread starts with `approvalPolicy=never`, `sandbox=read-only`, `ephemeral=true`; each turn repeats `sandboxPolicy=readOnly` and `approvalPolicy=never`. Live verification is pinned to the tested CLI version. |
//! | `antigravity` | yes | `HarnessOptions::harness_side_tools(HarnessSideTools::none())` disables every harness-side tool (and subagents); the turn is a single text exchange. Needs `GEMINI_API_KEY` for the model. |
//! | `muse` | **no** | `muse exec --json` has no approval round-trip ("policy decisions are journaled after the fact"), and read tools cannot be disabled. Write/shell/web can be turned off and `max_model_steps(1)` caps the loop, but the first tool still executes, so zero-tool reasoning cannot be guaranteed. Muse stays available for delegated runs. |
//! | `pi` | **no** | `pi` has no tool-approval gate and `pi --mode rpc` exposes no command to remove tools (`toolsRemoved` is a declaration in the system message, not an enforcement gate). Zero-tool reasoning cannot be guaranteed; pi stays available for delegated runs with `sandbox=true`. |
//!
//! The exclusion is a typed [`AgentError::Unsupported`] from
//! [`reasoning_support`] and from [`AgentReasoningProvider::generate_content`];
//! the assembly can use [`reasoning_exclusion`] for its diagnostics.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ibis_ai::error::AiError;
use ibis_ai::traits::{AIProvider, CostHint};
use ibis_ai::types::{Candidate, Content, GenerationConfig, Part, UsageMetadata};

use crate::{AgentBackend, AgentError, AgentVendor, Permission, SessionRequest};

/// How many tools a reasoning turn may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolsPolicy {
    /// No tools at all (the only policy S5 supports for every vendor).
    DenyAll,
    /// Read-only tools (a vendor may still be asked for `DenyAll`; the
    /// effective permission is clamped in [`ReasoningProfile::effective_permission`]).
    ReadOnly,
}

impl ToolsPolicy {
    /// Stable cache component.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DenyAll => "deny_all",
            Self::ReadOnly => "read_only",
        }
    }
}

impl std::fmt::Display for ToolsPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The strict per-vendor profile a reasoning endpoint runs under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningProfile {
    pub vendor: AgentVendor,
    /// Prepended (or sent through the SDK's system-prompt field) to the user
    /// turn. Never part of the cache identity.
    pub system_prompt: String,
    pub tools: ToolsPolicy,
    /// Requested permission; clamped to `ReadOnly` (and to `DenyAll` when
    /// `tools == DenyAll`) by [`Self::effective_permission`].
    pub permission: Permission,
}

impl ReasoningProfile {
    /// A deny-all profile with the given system prompt.
    pub fn new(vendor: AgentVendor, system_prompt: impl Into<String>) -> Self {
        Self {
            vendor,
            system_prompt: system_prompt.into(),
            tools: ToolsPolicy::DenyAll,
            permission: Permission::DenyAll,
        }
    }

    /// Build a profile from `ai.agent_backends.<key>.permissions.reasoning`.
    ///
    /// Reasoning is synchronous, so `ask` cannot park an approval; it maps to
    /// `DenyAll` (the safe choice) rather than silently allowing tools. `allow`
    /// is clamped to `ReadOnly` — reasoning never gets write/execute tools.
    pub fn from_permission(
        vendor: AgentVendor,
        system_prompt: impl Into<String>,
        permission: Permission,
    ) -> Self {
        let (tools, permission) = match permission {
            Permission::DenyAll | Permission::Ask => (ToolsPolicy::DenyAll, Permission::DenyAll),
            Permission::ReadOnly | Permission::Allow => {
                (ToolsPolicy::ReadOnly, Permission::ReadOnly)
            }
        };
        Self {
            vendor,
            system_prompt: system_prompt.into(),
            tools,
            permission,
        }
    }

    /// The permission a reasoning session may actually request: never above
    /// `ReadOnly`, and `DenyAll` whenever tools are denied.
    pub fn effective_permission(&self) -> Permission {
        match self.tools {
            ToolsPolicy::DenyAll => Permission::DenyAll,
            ToolsPolicy::ReadOnly => match self.permission {
                Permission::DenyAll => Permission::DenyAll,
                Permission::ReadOnly | Permission::Ask | Permission::Allow => Permission::ReadOnly,
            },
        }
    }

    /// Stable profile component of the cache identity: vendor + tools policy +
    /// effective permission. The system-prompt text is excluded per the frozen
    /// S5 contract (`{backend}:{model}:{profile}`); call sites that change the
    /// prompt must use a different model/profile or bypass the response cache.
    pub fn cache_key(&self) -> String {
        format!(
            "{}/{}/{}",
            self.vendor.key(),
            self.tools.as_str(),
            self.effective_permission().as_str()
        )
    }
}

/// Why a vendor cannot be used as a reasoning channel.
pub fn reasoning_exclusion(vendor: AgentVendor) -> Option<&'static str> {
    match vendor {
        AgentVendor::Muse => Some(
            "muse headless runs have no approval round-trip (`muse exec --json` journals policy \
             decisions after the fact) and read tools cannot be disabled, so zero tool execution \
             cannot be guaranteed; muse remains available for delegated runs",
        ),
        AgentVendor::Pi => Some(
            "pi has no tool-approval gate and `pi --mode rpc` exposes no command to remove tools, \
             so zero tool execution cannot be guaranteed; pi remains available for delegated runs \
             with sandbox=true",
        ),
        _ => None,
    }
}

/// Whether a vendor can be constrained to a single text turn with zero tools.
///
/// Returns [`AgentError::Unsupported`] with an actionable reason for the
/// excluded vendors (muse, pi). Every other vendor is implemented in
/// `crates/ibis-agents/src/vendors/*`.
pub fn reasoning_support(vendor: AgentVendor) -> Result<(), AgentError> {
    match reasoning_exclusion(vendor) {
        Some(reason) => Err(AgentError::Unsupported(reason.to_string())),
        None => Ok(()),
    }
}

/// Convenience predicate for assembly code.
pub fn supports_reasoning(vendor: AgentVendor) -> bool {
    reasoning_support(vendor).is_ok()
}

/// [`AIProvider`] over one constrained [`AgentBackend`].
pub struct AgentReasoningProvider {
    backend: Arc<dyn AgentBackend>,
    model: String,
    profile: ReasoningProfile,
    timeout: Duration,
    /// WQ-8 R1: agent backends authenticate through a vendor subscription or
    /// a free tier, so the default is [`CostHint::FREE`] ($0 API cost, tokens
    /// still counted). Assembly replaces it with the endpoint's paid prices
    /// when the user configured them.
    cost_hint: Option<CostHint>,
}

impl AgentReasoningProvider {
    /// Build a reasoning provider over one backend.
    ///
    /// Assembly wires an agent-kind endpoint like this:
    ///
    /// ```ignore
    /// let backend = registry.backend("opencode").expect("configured backend");
    /// let provider = AgentReasoningProvider::new(
    ///     backend.clone(),
    ///     endpoint.models.chat.clone(),
    ///     ReasoningProfile::new(AgentVendor::Opencode, ""),
    ///     Duration::from_secs(backend.settings().limits.timeout_secs.max(1)),
    /// );
    /// ```
    pub fn new(
        backend: Arc<dyn AgentBackend>,
        model: impl Into<String>,
        profile: ReasoningProfile,
        timeout: Duration,
    ) -> Self {
        Self {
            backend,
            model: model.into(),
            profile,
            timeout,
            cost_hint: Some(CostHint::FREE),
        }
    }

    /// WQ-8 R1: replaces the default [`CostHint::FREE`] with the endpoint's
    /// configured pricing. `None` restores the blended rate (an agent endpoint
    /// marked `paid` without prices).
    pub fn with_cost_hint(mut self, hint: Option<CostHint>) -> Self {
        self.cost_hint = hint;
        self
    }

    /// The backend this provider drives.
    pub fn backend(&self) -> &Arc<dyn AgentBackend> {
        &self.backend
    }

    /// The profile in force.
    pub fn profile(&self) -> &ReasoningProfile {
        &self.profile
    }

    /// The configured timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

#[async_trait]
impl AIProvider for AgentReasoningProvider {
    fn name(&self) -> &str {
        self.backend.vendor().key()
    }

    fn model(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn cost_hint(&self) -> Option<CostHint> {
        self.cost_hint
    }

    fn cache_identity(&self, _route_hint: &str) -> String {
        format!(
            "{}:{}:{}",
            self.backend.vendor().key(),
            self.model,
            self.profile.cache_key()
        )
    }

    async fn is_functional(&self) -> bool {
        if self.profile.vendor != self.backend.vendor() {
            return false;
        }
        if reasoning_support(self.backend.vendor()).is_err() {
            return false;
        }
        if !self.backend.settings().enabled {
            return false;
        }
        if !self.backend.detect().await.found {
            return false;
        }
        let auth = self.backend.auth_status().await;
        // `exposed = false` means the SDK does not report auth state; the
        // session start will surface a real authentication failure.
        !auth.exposed || auth.authenticated
    }

    async fn generate_content(
        &self,
        contents: &[Content],
        _config: GenerationConfig,
    ) -> Result<Candidate, AiError> {
        let name = self.backend.vendor().key();
        if self.profile.vendor != self.backend.vendor() {
            return Err(AiError::other(format!(
                "agent reasoning profile vendor `{}` does not match backend `{name}`",
                self.profile.vendor
            )));
        }
        reasoning_support(self.profile.vendor).map_err(|error| map_agent_error(name, error))?;

        let prompt = build_prompt(contents);
        if prompt.trim().is_empty() {
            return Err(AiError::other(format!(
                "agent reasoning for `{name}` received an empty prompt"
            )));
        }

        let workspace = ReasoningWorkspace::create()?;
        let request = SessionRequest {
            cwd: workspace.path().display().to_string(),
            // Reasoning sessions carry the system prompt here; the vendor
            // adapter maps it to the SDK's system-prompt field when one
            // exists, or prepends it to the user turn otherwise.
            prompt: self.profile.system_prompt.clone(),
            model: self.model.clone(),
            permission: self.profile.effective_permission(),
            // Codex is the only vendor with an explicit sandbox flag today.
            sandbox: self.profile.vendor == AgentVendor::Codex,
            max_turns: 1,
            timeout_secs: self.timeout.as_secs().max(1),
            fork_from: None,
        };

        let session = self
            .backend
            .start_session(request)
            .await
            .map_err(|error| map_agent_error(name, error))?;

        let outcome = match tokio::time::timeout(self.timeout, session.run(&prompt)).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => return Err(map_agent_error(name, error)),
            Err(_) => {
                // Cancel the in-flight turn. Do **not** call
                // `backend.shutdown()`: opencode's backend owns a process-wide
                // pooled server shared with delegated tasks, so a single
                // reasoning timeout must only abort/drop this session (the
                // pool ref is released by the session's Drop).
                let _ = session.abort().await;
                return Err(AiError::other(format!(
                    "agent reasoning timed out after {}s ({name}); the session was aborted",
                    self.timeout.as_secs()
                )));
            }
        };

        if outcome.text.trim().is_empty() {
            return Err(AiError::other(format!(
                "agent reasoning for `{name}` returned empty output (session `{}`, {} turn(s), \
                 {} tool event(s))",
                outcome.session_id,
                outcome.turns,
                outcome.tool_events.len()
            )));
        }

        if self.profile.tools == ToolsPolicy::DenyAll && !outcome.tool_events.is_empty() {
            return Err(AiError::other(format!(
                "agent reasoning for `{name}` executed {} tool(s) despite the deny-all profile: \
                 {}",
                outcome.tool_events.len(),
                outcome.tool_events.join("; ")
            )));
        }
        if !outcome.tool_events.is_empty() {
            tracing::debug!(
                provider = name,
                tools = outcome.tool_events.len(),
                "read-only reasoning turn executed tools"
            );
        }

        let usage_metadata = outcome.usage.as_ref().map(|usage| UsageMetadata {
            prompt_token_count: i64::try_from(usage.input_tokens).unwrap_or(i64::MAX),
            candidates_token_count: i64::try_from(usage.output_tokens).unwrap_or(i64::MAX),
            total_token_count: i64::try_from(
                usage.input_tokens.saturating_add(usage.output_tokens),
            )
            .unwrap_or(i64::MAX),
            cached_content_token_count: None,
        });

        Ok(Candidate {
            content: Content {
                role: "model".to_string(),
                parts: vec![Part {
                    text: outcome.text.trim().to_string(),
                }],
            },
            finish_reason: "STOP".to_string(),
            usage_metadata,
        })
    }

    async fn stop(&self) {
        self.backend.shutdown().await;
    }
}

/// Map the agent layer's errors onto the frozen `AiError` surface.
///
/// `Unsupported` keeps its variant (the assembly relies on it to degrade
/// explicitly); auth/not-found become `NotConfigured` with an actionable
/// message; transport-ish failures become `Other` and always name the backend.
fn map_agent_error(provider: &str, error: AgentError) -> AiError {
    match error {
        AgentError::Unsupported(reason) => AiError::Unsupported {
            provider: provider.to_string(),
            operation: format!("generate_content ({reason})"),
        },
        AgentError::Auth(reason) => AiError::NotConfigured {
            provider: format!(
                "{provider} ({reason}); authenticate the vendor CLI in Settings > Agents"
            ),
        },
        AgentError::NotFound(reason) => AiError::NotConfigured {
            provider: format!("{provider} ({reason})"),
        },
        AgentError::Timeout(reason) => AiError::other(format!(
            "agent reasoning timed out for `{provider}`: {reason}"
        )),
        AgentError::Process(reason) => AiError::other(format!(
            "agent backend `{provider}` process error: {reason}"
        )),
        AgentError::Protocol(reason) => AiError::other(format!(
            "agent backend `{provider}` protocol error: {reason}"
        )),
        AgentError::Io(reason) => {
            AiError::other(format!("agent backend `{provider}` I/O error: {reason}"))
        }
        AgentError::Denied(reason) => AiError::other(format!(
            "agent backend `{provider}` denied the reasoning request: {reason}"
        )),
    }
}

/// Collapse `Content` roles into the single text prompt a CLI agent accepts.
///
/// The role mapping mirrors the HTTP dialects (`""`/`user` -> user,
/// `model`/`assistant` -> assistant, anything else verbatim). A single
/// user/default content is passed through unchanged so ordinary prompts keep
/// no synthetic prefix.
fn build_prompt(contents: &[Content]) -> String {
    let mut rendered: Vec<String> = Vec::new();
    for content in contents {
        let text = content.joined_text();
        if text.trim().is_empty() {
            continue;
        }
        let label = match content.role.as_str() {
            "" | "user" => "User",
            "model" | "assistant" => "Assistant",
            "system" => "System",
            other => other,
        };
        rendered.push(format!("{label}: {text}"));
    }

    if rendered.len() == 1 {
        if let Some(single) = contents.iter().find(|c| !c.joined_text().trim().is_empty()) {
            if matches!(single.role.as_str(), "" | "user") {
                return single.joined_text();
            }
        }
    }
    rendered.join("\n\n")
}

/// Per-call isolated working directory for a reasoning session.
///
/// The agent CLIs want a real `cwd`; pointing them at an empty temp directory
/// keeps them away from the user's repository even if a tool somehow slips
/// through. The directory is removed on drop.
struct ReasoningWorkspace {
    path: PathBuf,
}

impl ReasoningWorkspace {
    fn create() -> Result<Self, AiError> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "ibis-reasoning-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).map_err(|error| {
            AiError::other(format!(
                "cannot create an isolated reasoning directory `{}`: {error}",
                path.display()
            ))
        })?;
        Ok(Self { path })
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for ReasoningWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::testing::{FakeError, FakeRunResult, RecordingBackend};
    use crate::UsageInfo;

    fn recording(vendor: AgentVendor) -> Arc<RecordingBackend> {
        Arc::new(RecordingBackend::new(vendor))
    }

    fn profile(tools: ToolsPolicy, permission: Permission) -> ReasoningProfile {
        ReasoningProfile {
            vendor: AgentVendor::Opencode,
            system_prompt: "SYSTEM PROMPT".to_string(),
            tools,
            permission,
        }
    }

    fn make_provider(
        backend: &Arc<RecordingBackend>,
        profile: ReasoningProfile,
        timeout: Duration,
    ) -> AgentReasoningProvider {
        AgentReasoningProvider::new(
            Arc::clone(backend) as Arc<dyn AgentBackend>,
            "opencode/deepseek-v4.1-flash-free",
            profile,
            timeout,
        )
    }

    fn outcome(text: &str) -> FakeRunResult {
        FakeRunResult::Ok(crate::SessionOutcome {
            session_id: "ses-test".to_string(),
            text: text.to_string(),
            turns: 1,
            usage: Some(UsageInfo {
                requests: 1,
                input_tokens: 11,
                output_tokens: 7,
                quota: String::new(),
                detail: "fake usage".to_string(),
                ..UsageInfo::default()
            }),
            tool_events: Vec::new(),
        })
    }

    #[tokio::test]
    async fn deny_all_profile_builds_one_constrained_text_turn() {
        let backend = recording(AgentVendor::Opencode);
        backend.set_run_result(outcome("PONG"));
        let provider = make_provider(
            &backend,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(30),
        );

        let candidate = provider
            .generate_content(
                &[Content::text("USER QUESTION")],
                GenerationConfig::default(),
            )
            .await
            .expect("generate");

        assert_eq!(candidate.content.joined_text(), "PONG");
        assert_eq!(candidate.content.role, "model");
        assert_eq!(candidate.finish_reason, "STOP");
        let usage = candidate.usage_metadata.expect("usage");
        assert_eq!(usage.prompt_token_count, 11);
        assert_eq!(usage.candidates_token_count, 7);
        assert_eq!(usage.total_token_count, 18);

        let requests = backend.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.permission, Permission::DenyAll);
        assert_eq!(request.max_turns, 1);
        assert!(!request.sandbox);
        assert_eq!(request.model, "opencode/deepseek-v4.1-flash-free");
        assert_eq!(request.prompt, "SYSTEM PROMPT");
        assert_eq!(request.timeout_secs, 30);
        assert!(request.cwd.contains("ibis-reasoning-"));

        assert_eq!(backend.run_prompts(), vec!["USER QUESTION".to_string()]);
    }

    #[tokio::test]
    async fn reasoning_workspace_is_removed_after_the_turn() {
        let backend = recording(AgentVendor::Opencode);
        backend.set_run_result(outcome("ok"));
        let provider = make_provider(
            &backend,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        );

        provider
            .generate_content(&[Content::text("hi")], GenerationConfig::default())
            .await
            .expect("generate");

        let cwd = backend.requests()[0].cwd.clone();
        assert!(
            !std::path::Path::new(&cwd).exists(),
            "the isolated reasoning cwd must be removed: {cwd}"
        );
    }

    #[tokio::test]
    async fn read_only_profile_is_clamped_and_sandboxes_codex() {
        let backend = recording(AgentVendor::Codex);
        backend.set_run_result(outcome("ok"));
        let mut profile = profile(ToolsPolicy::ReadOnly, Permission::Allow);
        profile.vendor = AgentVendor::Codex;
        let provider = make_provider(&backend, profile, Duration::from_secs(30));

        provider
            .generate_content(&[Content::text("hi")], GenerationConfig::default())
            .await
            .expect("generate");

        let request = &backend.requests()[0];
        assert_eq!(request.permission, Permission::ReadOnly);
        assert!(request.sandbox, "codex must run in a read-only sandbox");
        assert_eq!(request.max_turns, 1);
    }

    #[test]
    fn effective_permission_never_exceeds_read_only() {
        let mut profile = profile(ToolsPolicy::DenyAll, Permission::Allow);
        assert_eq!(profile.effective_permission(), Permission::DenyAll);
        profile.tools = ToolsPolicy::ReadOnly;
        assert_eq!(profile.effective_permission(), Permission::ReadOnly);
        profile.permission = Permission::Ask;
        assert_eq!(profile.effective_permission(), Permission::ReadOnly);
        profile.permission = Permission::DenyAll;
        assert_eq!(profile.effective_permission(), Permission::DenyAll);
    }

    #[test]
    fn from_permission_maps_ask_to_deny_all_and_allow_to_read_only() {
        let denied =
            ReasoningProfile::from_permission(AgentVendor::Claude, "p", Permission::DenyAll);
        assert_eq!(denied.tools, ToolsPolicy::DenyAll);
        assert_eq!(denied.effective_permission(), Permission::DenyAll);

        let asked = ReasoningProfile::from_permission(AgentVendor::Claude, "p", Permission::Ask);
        assert_eq!(asked.tools, ToolsPolicy::DenyAll);
        assert_eq!(asked.effective_permission(), Permission::DenyAll);

        let read_only =
            ReasoningProfile::from_permission(AgentVendor::Claude, "p", Permission::ReadOnly);
        assert_eq!(read_only.tools, ToolsPolicy::ReadOnly);
        assert_eq!(read_only.effective_permission(), Permission::ReadOnly);

        let allowed =
            ReasoningProfile::from_permission(AgentVendor::Claude, "p", Permission::Allow);
        assert_eq!(allowed.tools, ToolsPolicy::ReadOnly);
        assert_eq!(allowed.effective_permission(), Permission::ReadOnly);
    }

    #[tokio::test]
    async fn multi_content_prompt_keeps_roles() {
        let backend = recording(AgentVendor::Opencode);
        backend.set_run_result(outcome("ok"));
        let provider = make_provider(
            &backend,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        );

        let contents = vec![
            Content::text("first question"),
            Content {
                role: "model".to_string(),
                parts: vec![Part {
                    text: "earlier answer".to_string(),
                }],
            },
            Content {
                role: "system".to_string(),
                parts: vec![Part {
                    text: "policy".to_string(),
                }],
            },
        ];
        provider
            .generate_content(&contents, GenerationConfig::default())
            .await
            .expect("generate");

        let prompt = backend.run_prompts()[0].clone();
        assert!(prompt.contains("User: first question"));
        assert!(prompt.contains("Assistant: earlier answer"));
        assert!(prompt.contains("System: policy"));
    }

    #[tokio::test]
    async fn single_model_content_is_labelled() {
        let backend = recording(AgentVendor::Opencode);
        backend.set_run_result(outcome("ok"));
        let provider = make_provider(
            &backend,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        );
        let contents = vec![Content {
            role: "model".to_string(),
            parts: vec![Part {
                text: "prior".to_string(),
            }],
        }];
        provider
            .generate_content(&contents, GenerationConfig::default())
            .await
            .expect("generate");
        assert_eq!(backend.run_prompts()[0], "Assistant: prior");
    }

    #[tokio::test]
    async fn empty_prompt_and_empty_output_are_errors() {
        let backend = recording(AgentVendor::Opencode);
        backend.set_run_result(outcome("   "));
        let provider = make_provider(
            &backend,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        );

        let error = provider
            .generate_content(&[Content::text("   ")], GenerationConfig::default())
            .await
            .expect_err("empty prompt");
        assert!(error.to_string().contains("empty prompt"));
        assert!(
            backend.requests().is_empty(),
            "no session for an empty prompt"
        );

        let error = provider
            .generate_content(&[Content::text("hi")], GenerationConfig::default())
            .await
            .expect_err("empty output");
        assert!(error.to_string().contains("empty output"));
        assert_eq!(backend.requests().len(), 1);
    }

    #[tokio::test]
    async fn deny_all_rejects_executed_tools() {
        let backend = recording(AgentVendor::Opencode);
        backend.set_run_result(FakeRunResult::Ok(crate::SessionOutcome {
            session_id: "ses-tools".to_string(),
            text: "answer".to_string(),
            turns: 2,
            usage: None,
            tool_events: vec!["bash(echo hi)".to_string()],
        }));
        let provider = make_provider(
            &backend,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        );

        let error = provider
            .generate_content(&[Content::text("hi")], GenerationConfig::default())
            .await
            .expect_err("tools must be rejected");
        assert!(error.to_string().contains("executed 1 tool(s)"));
        assert!(error.to_string().contains("bash(echo hi)"));
    }

    #[tokio::test]
    async fn read_only_profile_tolerates_reported_tools() {
        let backend = recording(AgentVendor::Opencode);
        backend.set_run_result(FakeRunResult::Ok(crate::SessionOutcome {
            session_id: "ses-tools".to_string(),
            text: "answer".to_string(),
            turns: 1,
            usage: None,
            tool_events: vec!["read(src/lib.rs)".to_string()],
        }));
        let provider = make_provider(
            &backend,
            profile(ToolsPolicy::ReadOnly, Permission::ReadOnly),
            Duration::from_secs(5),
        );

        let candidate = provider
            .generate_content(&[Content::text("hi")], GenerationConfig::default())
            .await
            .expect("read-only tools are allowed");
        assert_eq!(candidate.content.joined_text(), "answer");
    }

    #[tokio::test]
    async fn timeout_aborts_the_session_without_draining_the_shared_pool() {
        let mut backend = RecordingBackend::new(AgentVendor::Opencode);
        backend.delay = Duration::from_secs(10);
        let backend = Arc::new(backend);
        let provider = make_provider(
            &backend,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_millis(50),
        );

        let error = provider
            .generate_content(&[Content::text("hi")], GenerationConfig::default())
            .await
            .expect_err("timeout");
        assert!(error.to_string().contains("agent reasoning timed out"));
        assert!(error.to_string().contains("opencode"));
        assert_eq!(backend.aborts.load(Ordering::SeqCst), 1);
        // The opencode backend's `shutdown` drains a process-wide pool shared
        // with delegated tasks; a single timeout must not call it.
        assert_eq!(backend.shutdowns.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn agent_errors_map_honestly() {
        let cases = [
            (
                FakeError::Unsupported,
                "not supported",
                "cannot run this fake",
            ),
            (FakeError::Auth, "not configured", "authenticate"),
            (FakeError::NotFound, "not configured", "not found"),
            (FakeError::Timeout, "timed out", "fake"),
            (FakeError::Process, "process error", "fake"),
            (FakeError::Protocol, "protocol error", "fake"),
            (FakeError::Io, "i/o error", "fake"),
            (FakeError::Denied, "denied", "fake"),
        ];

        for (fake, needle, detail) in cases {
            let backend = recording(AgentVendor::Opencode);
            backend.set_run_result(FakeRunResult::Err(fake));
            let provider = make_provider(
                &backend,
                profile(ToolsPolicy::DenyAll, Permission::DenyAll),
                Duration::from_secs(5),
            );
            let error = provider
                .generate_content(&[Content::text("hi")], GenerationConfig::default())
                .await
                .expect_err("error");
            let message = error.to_string();
            assert!(
                message.to_lowercase().contains(needle),
                "{fake:?}: `{message}` does not contain `{needle}`"
            );
            assert!(
                message.contains(detail),
                "{fake:?}: `{message}` does not contain `{detail}`"
            );
            if fake == FakeError::Unsupported {
                assert!(matches!(error, AiError::Unsupported { .. }));
            }
            if matches!(fake, FakeError::Auth | FakeError::NotFound) {
                assert!(matches!(error, AiError::NotConfigured { .. }));
            }
        }
    }

    #[tokio::test]
    async fn excluded_vendors_are_typed_unsupported() {
        for vendor in [AgentVendor::Pi, AgentVendor::Muse] {
            assert!(reasoning_support(vendor).is_err());
            assert!(!supports_reasoning(vendor));
            let reason = reasoning_exclusion(vendor).expect("exclusion");
            assert!(!reason.is_empty());

            let backend = recording(vendor);
            let mut profile = profile(ToolsPolicy::DenyAll, Permission::DenyAll);
            profile.vendor = vendor;
            let provider = make_provider(&backend, profile, Duration::from_secs(5));
            assert!(!provider.is_functional().await);

            let error = provider
                .generate_content(&[Content::text("hi")], GenerationConfig::default())
                .await
                .expect_err("excluded vendor");
            assert!(matches!(error, AiError::Unsupported { .. }));
            assert!(error.to_string().contains("generate_content"));
            assert!(
                backend.requests().is_empty(),
                "{vendor} must not start a session"
            );
        }
    }

    #[test]
    fn cache_identity_is_stable_and_sensitive() {
        let backend = recording(AgentVendor::Opencode);
        let backend: Arc<dyn AgentBackend> = backend;
        let base = ReasoningProfile::new(AgentVendor::Opencode, "prompt A");
        let a = AgentReasoningProvider::new(
            Arc::clone(&backend),
            "opencode/m1",
            base.clone(),
            Duration::from_secs(5),
        );
        let b = AgentReasoningProvider::new(
            Arc::clone(&backend),
            "opencode/m1",
            base.clone(),
            Duration::from_secs(5),
        );
        assert_eq!(a.cache_identity("auto"), b.cache_identity("auto"));
        assert_eq!(a.cache_identity("bulk"), a.cache_identity("quality"));

        let other_model = AgentReasoningProvider::new(
            Arc::clone(&backend),
            "opencode/m2",
            base.clone(),
            Duration::from_secs(5),
        );
        assert_ne!(a.cache_identity("auto"), other_model.cache_identity("auto"));

        let mut read_only = base.clone();
        read_only.tools = ToolsPolicy::ReadOnly;
        read_only.permission = Permission::ReadOnly;
        let other_tools = AgentReasoningProvider::new(
            Arc::clone(&backend),
            "opencode/m1",
            read_only,
            Duration::from_secs(5),
        );
        assert_ne!(a.cache_identity("auto"), other_tools.cache_identity("auto"));

        let mut prompt_changed = base;
        prompt_changed.system_prompt = "a completely different system prompt".to_string();
        let other_prompt = AgentReasoningProvider::new(
            Arc::clone(&backend),
            "opencode/m1",
            prompt_changed,
            Duration::from_secs(5),
        );
        assert_eq!(
            a.cache_identity("auto"),
            other_prompt.cache_identity("auto")
        );
    }

    #[tokio::test]
    async fn identity_and_functional_checks() {
        let backend = recording(AgentVendor::Opencode);
        let provider = make_provider(
            &backend,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        );
        assert_eq!(provider.name(), "opencode");
        assert_eq!(provider.model(), Some("opencode/deepseek-v4.1-flash-free"));
        assert!(provider.is_functional().await);

        let mut disabled = RecordingBackend::new(AgentVendor::Opencode);
        disabled.settings.enabled = false;
        let disabled = Arc::new(disabled);
        let p = make_provider(
            &disabled,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        );
        assert!(!p.is_functional().await);

        let mut missing = RecordingBackend::new(AgentVendor::Opencode);
        missing.detection.found = false;
        let missing = Arc::new(missing);
        let p = make_provider(
            &missing,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        );
        assert!(!p.is_functional().await);

        let mut logged_out = RecordingBackend::new(AgentVendor::Opencode);
        logged_out.auth.exposed = true;
        logged_out.auth.authenticated = false;
        let logged_out = Arc::new(logged_out);
        let p = make_provider(
            &logged_out,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        );
        assert!(!p.is_functional().await);

        let mut unexposed = RecordingBackend::new(AgentVendor::Opencode);
        unexposed.auth.exposed = false;
        unexposed.auth.authenticated = false;
        let unexposed = Arc::new(unexposed);
        let p = make_provider(
            &unexposed,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        );
        assert!(p.is_functional().await);
    }

    #[tokio::test]
    async fn vendor_mismatch_is_rejected_before_any_session() {
        let backend = recording(AgentVendor::Opencode);
        let mut profile = profile(ToolsPolicy::DenyAll, Permission::DenyAll);
        profile.vendor = AgentVendor::Claude;
        let provider = make_provider(&backend, profile, Duration::from_secs(5));

        let error = provider
            .generate_content(&[Content::text("hi")], GenerationConfig::default())
            .await
            .expect_err("mismatch");
        assert!(error.to_string().contains("does not match"));
        assert!(backend.requests().is_empty());
    }

    #[tokio::test]
    async fn provider_is_usable_as_the_frozen_trait_object() {
        let backend = recording(AgentVendor::Opencode);
        let provider: Arc<dyn AIProvider> = Arc::new(make_provider(
            &backend,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        ));
        assert_eq!(provider.name(), "opencode");
        assert_eq!(
            provider.cache_identity("auto"),
            "opencode:opencode/deepseek-v4.1-flash-free:opencode/deny_all/deny_all"
        );
        provider.stop().await;
    }

    #[tokio::test]
    async fn stop_calls_backend_shutdown() {
        let backend = recording(AgentVendor::Opencode);
        let provider = make_provider(
            &backend,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        );
        provider.stop().await;
        assert_eq!(backend.shutdowns.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn profile_cache_key_excludes_the_system_prompt() {
        let a = ReasoningProfile::new(AgentVendor::Claude, "one");
        let b = ReasoningProfile::new(AgentVendor::Claude, "two");
        assert_eq!(a.cache_key(), b.cache_key());
        assert_eq!(a.cache_key(), "claude/deny_all/deny_all");
        assert_eq!(ToolsPolicy::ReadOnly.as_str(), "read_only");
        assert_eq!(Permission::ReadOnly.as_str(), "read_only");
    }

    /// WQ-8 R1: agent backends bill through a subscription/free tier, so the
    /// default is $0 API cost; an explicit paid hint overrides it.
    #[test]
    fn cost_hint_defaults_to_free_and_is_overridable() {
        let backend = recording(AgentVendor::Opencode);
        let provider = make_provider(
            &backend,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        );
        assert_eq!(provider.cost_hint(), Some(CostHint::FREE));
        let paid = provider.with_cost_hint(Some(CostHint::new(1.0, 4.0)));
        assert_eq!(paid.cost_hint(), Some(CostHint::new(1.0, 4.0)));
        let blended = make_provider(
            &backend,
            profile(ToolsPolicy::DenyAll, Permission::DenyAll),
            Duration::from_secs(5),
        )
        .with_cost_hint(None);
        assert_eq!(blended.cost_hint(), None);
    }
}
