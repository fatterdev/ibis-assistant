//! pi coding-agent adapter (`pi-codes`).

use std::time::Duration;

use async_trait::async_trait;

use crate::process;
use crate::session;
use crate::{
    AgentBackend, AgentError, AgentSession, AgentVendor, AuthStatus, BackendSettings, Detection,
    HealthReport, LoginFlow, ModelInfo, SessionRequest, UsageInfo,
};

/// pi has no tool-approval gate and `pi-codes` exposes no tool-removal command,
/// so a delegated run is only acceptable inside an explicit external sandbox.
/// This build does not ship a sandbox/container runner, so the honest answer is
/// a typed `Unsupported` naming the missing capability.
pub(crate) async fn start_delegated_session(
    _backend: &dyn AgentBackend,
    req: SessionRequest,
) -> Result<Box<dyn AgentSession>, AgentError> {
    if !req.sandbox {
        return Err(AgentError::Denied(
            "pi has no tool-approval gate; delegated runs require sandbox=true".to_string(),
        ));
    }
    Err(AgentError::Unsupported(
        "pi has no tool-approval gate and `pi-codes` exposes no sandbox/container runner; this \
         build cannot enforce the required sandbox for a delegated run. Use deny_all/read_only \
         with another backend, or wire an external sandbox runner"
            .to_string(),
    ))
}

pub(crate) struct PiBackend {
    settings: BackendSettings,
}

impl PiBackend {
    pub(crate) fn new(settings: BackendSettings) -> Self {
        Self { settings }
    }
}

#[async_trait]
impl AgentBackend for PiBackend {
    fn vendor(&self) -> AgentVendor {
        AgentVendor::Pi
    }

    fn settings(&self) -> &BackendSettings {
        &self.settings
    }

    async fn detect(&self) -> Detection {
        process::detect_vendor(AgentVendor::Pi, &self.settings.binary).await
    }

    /// `pi auth check` is the only auth surface the CLI offers; the SDK does
    /// not model it, so the probe is best-effort and reported honestly.
    async fn auth_status(&self) -> AuthStatus {
        let path = match process::find_binary(&self.settings.binary) {
            Ok(path) => path,
            Err(error) => {
                return AuthStatus {
                    exposed: false,
                    authenticated: false,
                    identity: String::new(),
                    plan: String::new(),
                    detail: format!("not exposed by pi-codes; {error}"),
                };
            }
        };

        match process::run_capture(&path, &["auth", "check"], Duration::from_secs(5)).await {
            Ok(output) if output.success => {
                let text = if output.stdout.trim().is_empty() {
                    output.stderr.trim()
                } else {
                    output.stdout.trim()
                };
                AuthStatus {
                    exposed: true,
                    authenticated: true,
                    identity: String::new(),
                    plan: String::new(),
                    detail: format!("pi auth check: {}", process::truncate(text, 300)),
                }
            }
            Ok(output) => {
                let text = if output.stderr.trim().is_empty() {
                    output.stdout.trim()
                } else {
                    output.stderr.trim()
                };
                if auth_check_unavailable(text) {
                    AuthStatus {
                        exposed: false,
                        authenticated: false,
                        identity: String::new(),
                        plan: String::new(),
                        detail: format!(
                            "not exposed by pi-codes; `pi auth check` is not available: {}",
                            process::truncate(text, 300)
                        ),
                    }
                } else {
                    AuthStatus {
                        exposed: true,
                        authenticated: false,
                        identity: String::new(),
                        plan: String::new(),
                        detail: format!(
                            "`pi auth check` exited with {:?}: {}",
                            output.code,
                            process::truncate(text, 300)
                        ),
                    }
                }
            }
            Err(error) => AuthStatus {
                exposed: false,
                authenticated: false,
                identity: String::new(),
                plan: String::new(),
                detail: format!("not exposed by pi-codes; `pi auth check` failed: {error}"),
            },
        }
    }

    async fn login_start(&self) -> Result<LoginFlow, AgentError> {
        Err(AgentError::Unsupported(
            "pi-codes does not expose a login flow; authenticate the provider through the pi \
             CLI or environment variables"
                .to_string(),
        ))
    }

    async fn login_status(&self, flow_id: &str) -> Result<LoginFlow, AgentError> {
        Err(AgentError::Unsupported(format!(
            "pi-codes does not expose a login flow (id `{flow_id}`)"
        )))
    }

    async fn login_complete(&self, flow_id: &str, _code: &str) -> Result<LoginFlow, AgentError> {
        Err(AgentError::Unsupported(format!(
            "pi-codes does not expose a login flow (id `{flow_id}`)"
        )))
    }

    async fn login_cancel(&self, flow_id: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported(format!(
            "pi-codes does not expose a login flow (id `{flow_id}`)"
        )))
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, AgentError> {
        Err(AgentError::Unsupported(
            "pi-codes does not expose a model catalog in S4; run `pi models` and set \
             `models.chat`"
                .to_string(),
        ))
    }

    /// pi reports per-turn usage in its event stream; there is no account
    /// usage endpoint, so no numbers are invented here.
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
}

/// Distinguish "the CLI has no `auth` command" from "the CLI says you are not
/// logged in". Only the former means auth status is not exposed.
fn auth_check_unavailable(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "unknown command",
        "unrecognized command",
        "not a command",
        "no such command",
        "invalid command",
        "unknown subcommand",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_auth_command_is_detected_but_a_logged_out_message_is_not() {
        assert!(auth_check_unavailable("error: unknown command 'auth'"));
        assert!(auth_check_unavailable("Unknown subcommand: check"));
        assert!(!auth_check_unavailable("not logged in; run `pi login`"));
        assert!(!auth_check_unavailable(""));
    }
}
