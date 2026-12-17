//! Public types and traits of the agent-backend layer (WQ-8, frozen contract §4.2).
//!
//! Everything here is a plain serde DTO so the settings API can serialize it
//! directly; no SDK type leaks through this surface.

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// The six agent vendors covered by `rust-code-agent-sdks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentVendor {
    Claude,
    Codex,
    Opencode,
    Muse,
    Antigravity,
    Pi,
}

impl AgentVendor {
    /// Configuration key (`ai.agent_backends.<key>`).
    pub fn key(&self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Opencode => "opencode",
            Self::Muse => "muse",
            Self::Antigravity => "antigravity",
            Self::Pi => "pi",
        }
    }

    /// Default CLI binary name.
    ///
    /// The configuration key stays `antigravity`, but its runtime binary is
    /// the PyPI-shipped `localharness` (the `antigravity` name on PATH is the
    /// Electron IDE, not the agent runtime).
    pub fn cli_name(&self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Opencode => "opencode",
            Self::Muse => "muse",
            Self::Antigravity => "localharness",
            Self::Pi => "pi",
        }
    }

    /// CLI/wheel version this crate was validated against (drift diagnostics).
    pub fn tested_version(&self) -> &'static str {
        match self {
            Self::Claude => "2.1.322",
            Self::Codex => "0.167.1",
            Self::Opencode => "1.19.5",
            Self::Muse => "1.4.15",
            Self::Antigravity => "0.1.23",
            Self::Pi => "1.5.2",
        }
    }

    /// All vendors in contract order.
    pub fn all() -> [AgentVendor; 6] {
        [
            Self::Claude,
            Self::Codex,
            Self::Opencode,
            Self::Muse,
            Self::Antigravity,
            Self::Pi,
        ]
    }
}

impl std::fmt::Display for AgentVendor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.key())
    }
}

/// Tool-permission policy for one role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// No tools at all (default).
    #[default]
    DenyAll,
    /// Read-only tools.
    ReadOnly,
    /// Park each request for an explicit approval.
    Ask,
    /// No gate (still subject to the sandbox flag).
    Allow,
}

impl Permission {
    /// Stable wire/cache string (`deny_all`, ...). Matches the serde shape.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DenyAll => "deny_all",
            Self::ReadOnly => "read_only",
            Self::Ask => "ask",
            Self::Allow => "allow",
        }
    }
}

/// Per-role permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Permissions {
    pub reasoning: Permission,
    pub delegation: Permission,
}

impl Default for Permissions {
    fn default() -> Self {
        Self {
            reasoning: Permission::DenyAll,
            delegation: Permission::Ask,
        }
    }
}

/// Per-backend concurrency/timeout limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub max_concurrent_sessions: usize,
    pub timeout_secs: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_concurrent_sessions: 2,
            timeout_secs: 180,
        }
    }
}

/// Delegated-run budget (E16, consumed in S6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DelegationLimits {
    pub enabled: bool,
    pub max_turns: u32,
    pub timeout_secs: u64,
}

impl Default for DelegationLimits {
    fn default() -> Self {
        Self {
            enabled: false,
            max_turns: 40,
            timeout_secs: 3600,
        }
    }
}

/// Runtime form of `ai.agent_backends.<key>` (config is owned by `ibis-core`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackendSettings {
    /// Explicit opt-in: disabled backends can be detected/inspected but not run.
    pub enabled: bool,
    pub binary: String,
    /// Server/harness URL when applicable (opencode serve, antigravity harness).
    pub url: String,
    /// Start the vendor server/harness automatically when a session needs it.
    pub auto_start: bool,
    pub permissions: Permissions,
    pub limits: Limits,
    pub delegation: DelegationLimits,
}

impl Default for BackendSettings {
    fn default() -> Self {
        Self::for_vendor(AgentVendor::Claude)
    }
}

impl BackendSettings {
    /// Per-vendor defaults from the frozen contract table (§2.5).
    pub fn for_vendor(vendor: AgentVendor) -> Self {
        let delegation = match vendor {
            // pi has no approval gate: delegation stays denied unless the
            // caller explicitly opts in *and* requests a sandbox.
            AgentVendor::Pi => Permission::DenyAll,
            _ => Permission::Ask,
        };
        Self {
            enabled: false,
            binary: vendor.cli_name().to_string(),
            url: String::new(),
            // Only opencode runs a managed local server by default.
            auto_start: matches!(vendor, AgentVendor::Opencode),
            permissions: Permissions {
                reasoning: Permission::DenyAll,
                delegation,
            },
            limits: Limits::default(),
            delegation: DelegationLimits::default(),
        }
    }
}

/// Result of a PATH/version probe.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Detection {
    pub found: bool,
    pub path: String,
    pub version: String,
    pub expected_version: String,
    /// Parsed version differs from the tested pin.
    pub drift: bool,
    pub detail: String,
}

/// Vendor credential status (read-only; ibis never stores agent keys).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthStatus {
    /// True when the vendor SDK actually reports auth state; `authenticated`
    /// is meaningful only then. False means "not exposed by this SDK".
    pub exposed: bool,
    pub authenticated: bool,
    /// Email / organization / account id where the vendor exposes one.
    pub identity: String,
    /// Subscription plan where the vendor exposes one.
    pub plan: String,
    pub detail: String,
}

/// Lifecycle of one login flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginStatus {
    /// Flow is being started.
    #[default]
    Pending,
    /// URL (and optionally a device code) is available for the user.
    AwaitingCode,
    Complete,
    Failed,
    Cancelled,
}

impl LoginStatus {
    /// Terminal states never transition again.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Complete | Self::Failed | Self::Cancelled)
    }
}

/// Parkable login flow state (URL + optional device code).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoginFlow {
    pub id: String,
    pub url: String,
    pub code: String,
    /// True when the flow expects the user to paste a code/URL confirmation
    /// (Claude PTY, Codex device code, Muse device code); false for pure
    /// browser/URL flows.
    pub code_required: bool,
    pub status: LoginStatus,
    pub message: String,
    /// WQ-8 A6 (additive): how the user authenticates —
    /// `device_code|browser|api_key|none`. Empty when the adapter does not
    /// report it (legacy payloads decode to an empty string).
    #[serde(default)]
    pub login_mode: String,
}

/// One selectable model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelInfo {
    pub id: String,
    pub label: String,
}

/// Usage/quota where the vendor exposes it. Never estimated.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageInfo {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Human-readable quota window (vendor-provided), empty when unknown.
    pub quota: String,
    pub detail: String,
    /// WQ-8 A6 (additive): how this backend is authenticated —
    /// `device_code|browser|api_key|none`. Empty when the vendor does not
    /// report it (legacy payloads decode to an empty string).
    #[serde(default)]
    pub login_mode: String,
}

/// Health probe result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthReport {
    pub healthy: bool,
    pub detail: String,
}

/// Input for one agent session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionRequest {
    pub cwd: String,
    pub prompt: String,
    pub model: String,
    pub permission: Permission,
    pub sandbox: bool,
    pub max_turns: u32,
    pub timeout_secs: u64,
    pub fork_from: Option<String>,
}

impl Default for SessionRequest {
    fn default() -> Self {
        Self {
            cwd: String::new(),
            prompt: String::new(),
            model: String::new(),
            permission: Permission::DenyAll,
            sandbox: false,
            max_turns: 40,
            timeout_secs: 180,
            fork_from: None,
        }
    }
}

/// Result of one session turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionOutcome {
    pub session_id: String,
    pub text: String,
    pub turns: u32,
    pub usage: Option<UsageInfo>,
    /// Human-readable summary of executed tools.
    pub tool_events: Vec<String>,
}

/// Errors surfaced by every adapter. Variants are frozen by the contract.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("authentication required: {0}")]
    Auth(String),
    #[error("timeout: {0}")]
    Timeout(String),
    #[error("process error: {0}")]
    Process(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("denied: {0}")]
    Denied(String),
}

/// One vendor adapter.
#[async_trait]
pub trait AgentBackend: Send + Sync {
    fn vendor(&self) -> AgentVendor;
    fn settings(&self) -> &BackendSettings;
    async fn detect(&self) -> Detection;
    async fn auth_status(&self) -> AuthStatus;
    async fn login_start(&self) -> Result<LoginFlow, AgentError>;
    async fn login_status(&self, flow_id: &str) -> Result<LoginFlow, AgentError>;
    async fn login_complete(&self, flow_id: &str, code: &str) -> Result<LoginFlow, AgentError>;
    async fn login_cancel(&self, flow_id: &str) -> Result<(), AgentError>;
    async fn models(&self) -> Result<Vec<ModelInfo>, AgentError>;
    async fn usage(&self) -> Result<Option<UsageInfo>, AgentError>;
    async fn health(&self) -> HealthReport;
    async fn start_session(&self, req: SessionRequest)
        -> Result<Box<dyn AgentSession>, AgentError>;
    async fn shutdown(&self) {}
}

/// One running agent session (reasoning or delegated).
#[async_trait]
pub trait AgentSession: Send + Sync {
    fn id(&self) -> &str;
    async fn run(&self, prompt: &str) -> Result<SessionOutcome, AgentError>;
    async fn abort(&self) -> Result<(), AgentError>;
    async fn fork(&self) -> Result<Box<dyn AgentSession>, AgentError>;
}

/// Default login-flow lifetime (contract: 10 minutes).
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(600);

#[cfg(test)]
mod tests {
    use super::*;

    /// A6: payloads written before `login_mode` existed decode with an empty
    /// default instead of failing.
    #[test]
    fn legacy_usage_and_login_payloads_decode_with_default_login_mode() {
        let usage: UsageInfo = serde_json::from_value(serde_json::json!({
            "requests": 3,
            "input_tokens": 10,
            "output_tokens": 20,
            "quota": "100/day",
            "detail": "vendor"
        }))
        .expect("legacy usage");
        assert_eq!(usage.requests, 3);
        assert!(usage.login_mode.is_empty());

        let flow: LoginFlow = serde_json::from_value(serde_json::json!({
            "id": "flow-1",
            "url": "https://example.test",
            "code": "ABCD",
            "code_required": true,
            "status": "awaiting_code",
            "message": "waiting"
        }))
        .expect("legacy login flow");
        assert!(flow.login_mode.is_empty());
        assert_eq!(flow.status, LoginStatus::AwaitingCode);
    }

    /// A6: the additive field survives a JSON round-trip.
    #[test]
    fn login_mode_round_trips_on_usage_and_login_flow() {
        let usage = UsageInfo {
            requests: 1,
            login_mode: "api_key".to_string(),
            ..UsageInfo::default()
        };
        let value = serde_json::to_value(&usage).expect("serialize usage");
        assert_eq!(value["login_mode"], "api_key");
        let decoded: UsageInfo = serde_json::from_value(value).expect("decode usage");
        assert_eq!(decoded, usage);

        let flow = LoginFlow {
            id: "flow-2".to_string(),
            status: LoginStatus::AwaitingCode,
            login_mode: "device_code".to_string(),
            ..LoginFlow::default()
        };
        let value = serde_json::to_value(&flow).expect("serialize flow");
        assert_eq!(value["login_mode"], "device_code");
        let decoded: LoginFlow = serde_json::from_value(value).expect("decode flow");
        assert_eq!(decoded, flow);
    }
}
