//! Test doubles for consumers of the agent layer.
//!
//! `FakeBackend` is public (not feature-gated) so downstream crates and
//! integration tests can build registries without vendor binaries.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use crate::{
    AgentBackend, AgentError, AgentSession, AgentVendor, AuthStatus, BackendSettings, Detection,
    HealthReport, LoginFlow, LoginStatus, ModelInfo, SessionOutcome, SessionRequest, UsageInfo,
};

/// Configurable in-memory backend.
#[derive(Debug, Clone)]
pub struct FakeBackend {
    pub vendor: AgentVendor,
    pub settings: BackendSettings,
    pub detection: Detection,
    pub auth: AuthStatus,
    pub health: HealthReport,
    pub models: Vec<ModelInfo>,
    pub usage: Option<UsageInfo>,
    pub login_flow: LoginFlow,
    pub login_supported: bool,
    pub sessions_supported: bool,
    /// Number of `shutdown` calls, shared across clones.
    pub shutdowns: Arc<AtomicUsize>,
    /// Whether the fake considers itself running.
    pub running: Arc<AtomicBool>,
}

impl FakeBackend {
    pub fn new(vendor: AgentVendor) -> Self {
        let expected = vendor.tested_version().to_string();
        Self {
            vendor,
            settings: BackendSettings::for_vendor(vendor),
            detection: Detection {
                found: true,
                path: format!("/fake/{}", vendor.cli_name()),
                version: expected.clone(),
                expected_version: expected,
                drift: false,
                detail: "fake detection".to_string(),
            },
            auth: AuthStatus {
                exposed: true,
                authenticated: true,
                identity: "fake@example.test".to_string(),
                plan: "test".to_string(),
                detail: "fake auth".to_string(),
            },
            health: HealthReport {
                healthy: true,
                detail: "fake health".to_string(),
            },
            models: vec![ModelInfo {
                id: "fake-model".to_string(),
                label: "Fake Model".to_string(),
            }],
            usage: Some(UsageInfo {
                requests: 1,
                input_tokens: 2,
                output_tokens: 3,
                quota: "fake quota".to_string(),
                detail: "fake usage".to_string(),
                ..UsageInfo::default()
            }),
            login_flow: LoginFlow {
                id: "fake-login".to_string(),
                url: "https://example.test/login".to_string(),
                code: "FAKE-CODE".to_string(),
                code_required: matches!(
                    vendor,
                    AgentVendor::Claude | AgentVendor::Codex | AgentVendor::Muse
                ),
                status: LoginStatus::AwaitingCode,
                message: "fake login".to_string(),
                ..LoginFlow::default()
            },
            login_supported: true,
            sessions_supported: true,
            shutdowns: Arc::new(AtomicUsize::new(0)),
            running: Arc::new(AtomicBool::new(true)),
        }
    }
}

#[async_trait]
impl AgentBackend for FakeBackend {
    fn vendor(&self) -> AgentVendor {
        self.vendor
    }

    fn settings(&self) -> &BackendSettings {
        &self.settings
    }

    async fn detect(&self) -> Detection {
        self.detection.clone()
    }

    async fn auth_status(&self) -> AuthStatus {
        self.auth.clone()
    }

    async fn login_start(&self) -> Result<LoginFlow, AgentError> {
        if !self.login_supported {
            return Err(AgentError::Unsupported(format!(
                "fake {} backend does not support login",
                self.vendor
            )));
        }
        Ok(self.login_flow.clone())
    }

    async fn login_status(&self, flow_id: &str) -> Result<LoginFlow, AgentError> {
        if self.login_flow.id == flow_id {
            Ok(self.login_flow.clone())
        } else {
            Err(AgentError::NotFound(format!(
                "login flow `{flow_id}` not found"
            )))
        }
    }

    async fn login_complete(&self, flow_id: &str, _code: &str) -> Result<LoginFlow, AgentError> {
        let mut flow = self.login_status(flow_id).await?;
        flow.status = LoginStatus::Complete;
        flow.message = "fake login complete".to_string();
        Ok(flow)
    }

    async fn login_cancel(&self, flow_id: &str) -> Result<(), AgentError> {
        self.login_status(flow_id).await?;
        Ok(())
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, AgentError> {
        Ok(self.models.clone())
    }

    async fn usage(&self) -> Result<Option<UsageInfo>, AgentError> {
        Ok(self.usage.clone())
    }

    async fn health(&self) -> HealthReport {
        self.health.clone()
    }

    async fn start_session(
        &self,
        req: SessionRequest,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        if !self.sessions_supported {
            return Err(AgentError::Unsupported(format!(
                "fake {} backend does not support sessions",
                self.vendor
            )));
        }
        Ok(Box::new(FakeSession {
            id: format!("{}-fake-session", self.vendor.key()),
            text: req.prompt,
            aborted: Arc::new(AtomicBool::new(false)),
        }))
    }

    async fn shutdown(&self) {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
    }
}

/// In-memory session returned by [`FakeBackend`].
#[derive(Debug, Clone)]
pub struct FakeSession {
    id: String,
    text: String,
    aborted: Arc<AtomicBool>,
}

impl FakeSession {
    pub fn was_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl AgentSession for FakeSession {
    fn id(&self) -> &str {
        &self.id
    }

    async fn run(&self, prompt: &str) -> Result<SessionOutcome, AgentError> {
        Ok(SessionOutcome {
            session_id: self.id.clone(),
            text: format!("{} {prompt}", self.text).trim().to_string(),
            turns: 1,
            usage: None,
            tool_events: Vec::new(),
        })
    }

    async fn abort(&self) -> Result<(), AgentError> {
        self.aborted.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn fork(&self) -> Result<Box<dyn AgentSession>, AgentError> {
        Ok(Box::new(Self {
            id: format!("{}-fork", self.id),
            text: self.text.clone(),
            aborted: Arc::new(AtomicBool::new(false)),
        }))
    }
}

/// What a [`RecordingSession`] returns from `run`.
#[derive(Debug, Clone)]
pub enum FakeRunResult {
    Ok(SessionOutcome),
    Err(FakeError),
}

impl Default for FakeRunResult {
    fn default() -> Self {
        Self::Ok(SessionOutcome {
            session_id: "fake-recording-session".to_string(),
            text: "fake answer".to_string(),
            turns: 1,
            usage: None,
            tool_events: Vec::new(),
        })
    }
}

/// Typed error selector so tests can exercise the `AgentError` mapping
/// without constructing non-`Clone` errors in shared state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeError {
    Unsupported,
    NotFound,
    Auth,
    Timeout,
    Process,
    Protocol,
    Io,
    Denied,
}

impl FakeError {
    pub fn to_agent_error(self, vendor: AgentVendor) -> AgentError {
        match self {
            Self::Unsupported => {
                AgentError::Unsupported(format!("{vendor} cannot run this fake session"))
            }
            Self::NotFound => AgentError::NotFound(format!("{vendor} binary not found (fake)")),
            Self::Auth => AgentError::Auth(format!("{vendor} is not authenticated (fake)")),
            Self::Timeout => AgentError::Timeout(format!("{vendor} timed out (fake)")),
            Self::Process => AgentError::Process(format!("{vendor} process failed (fake)")),
            Self::Protocol => AgentError::Protocol(format!("{vendor} protocol failed (fake)")),
            Self::Io => AgentError::Io(format!("{vendor} io failed (fake)")),
            Self::Denied => AgentError::Denied(format!("{vendor} denied the request (fake)")),
        }
    }
}

/// Backend double that records every [`SessionRequest`] and every `run`
/// prompt, and returns a configurable outcome after an optional delay.
///
/// This is the S5 reasoning-test seam: unlike [`FakeBackend`] it exposes the
/// request the adapter built, the delay needed to exercise timeouts, and the
/// abort/shutdown counters needed to prove cleanup.
#[derive(Debug, Clone)]
pub struct RecordingBackend {
    pub vendor: AgentVendor,
    pub settings: BackendSettings,
    pub detection: Detection,
    pub auth: AuthStatus,
    /// Every request passed to `start_session`, in order.
    pub requests: Arc<Mutex<Vec<SessionRequest>>>,
    /// Every prompt passed to `AgentSession::run`, in order.
    pub run_prompts: Arc<Mutex<Vec<String>>>,
    pub run_result: Arc<Mutex<FakeRunResult>>,
    /// Delay before `run` returns (and before it checks the abort flag).
    pub delay: Duration,
    pub aborts: Arc<AtomicUsize>,
    pub shutdowns: Arc<AtomicUsize>,
    pub sessions_started: Arc<AtomicUsize>,
}

impl RecordingBackend {
    pub fn new(vendor: AgentVendor) -> Self {
        let expected = vendor.tested_version().to_string();
        let mut settings = BackendSettings::for_vendor(vendor);
        settings.enabled = true;
        Self {
            vendor,
            settings,
            detection: Detection {
                found: true,
                path: format!("/fake/{}", vendor.cli_name()),
                version: expected.clone(),
                expected_version: expected,
                drift: false,
                detail: "fake detection".to_string(),
            },
            auth: AuthStatus {
                exposed: true,
                authenticated: true,
                identity: "fake@example.test".to_string(),
                plan: "test".to_string(),
                detail: "fake auth".to_string(),
            },
            requests: Arc::new(Mutex::new(Vec::new())),
            run_prompts: Arc::new(Mutex::new(Vec::new())),
            run_result: Arc::new(Mutex::new(FakeRunResult::default())),
            delay: Duration::ZERO,
            aborts: Arc::new(AtomicUsize::new(0)),
            shutdowns: Arc::new(AtomicUsize::new(0)),
            sessions_started: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Replace the result `run` returns.
    pub fn set_run_result(&self, result: FakeRunResult) {
        *self.run_result.lock().expect("run_result") = result;
    }

    /// The requests recorded so far.
    pub fn requests(&self) -> Vec<SessionRequest> {
        self.requests.lock().expect("requests").clone()
    }

    /// The prompts recorded so far.
    pub fn run_prompts(&self) -> Vec<String> {
        self.run_prompts.lock().expect("run_prompts").clone()
    }
}

#[async_trait]
impl AgentBackend for RecordingBackend {
    fn vendor(&self) -> AgentVendor {
        self.vendor
    }

    fn settings(&self) -> &BackendSettings {
        &self.settings
    }

    async fn detect(&self) -> Detection {
        self.detection.clone()
    }

    async fn auth_status(&self) -> AuthStatus {
        self.auth.clone()
    }

    async fn login_start(&self) -> Result<LoginFlow, AgentError> {
        Err(AgentError::Unsupported(format!(
            "fake {} backend does not support login",
            self.vendor
        )))
    }

    async fn login_status(&self, flow_id: &str) -> Result<LoginFlow, AgentError> {
        Err(AgentError::NotFound(format!(
            "login flow `{flow_id}` not found"
        )))
    }

    async fn login_complete(&self, _flow_id: &str, _code: &str) -> Result<LoginFlow, AgentError> {
        Err(AgentError::Unsupported("fake login".to_string()))
    }

    async fn login_cancel(&self, _flow_id: &str) -> Result<(), AgentError> {
        Ok(())
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, AgentError> {
        Ok(Vec::new())
    }

    async fn usage(&self) -> Result<Option<UsageInfo>, AgentError> {
        Ok(None)
    }

    async fn health(&self) -> HealthReport {
        HealthReport {
            healthy: self.detection.found,
            detail: "fake health".to_string(),
        }
    }

    async fn start_session(
        &self,
        req: SessionRequest,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        self.requests.lock().expect("requests").push(req);
        self.sessions_started.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(RecordingSession {
            id: format!("{}-recording-session", self.vendor.key()),
            vendor: self.vendor,
            run_prompts: Arc::clone(&self.run_prompts),
            run_result: Arc::clone(&self.run_result),
            delay: self.delay,
            aborted: Arc::new(AtomicBool::new(false)),
            aborts: Arc::clone(&self.aborts),
        }))
    }

    async fn shutdown(&self) {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
    }
}

/// Session returned by [`RecordingBackend`].
#[derive(Debug, Clone)]
pub struct RecordingSession {
    id: String,
    vendor: AgentVendor,
    run_prompts: Arc<Mutex<Vec<String>>>,
    run_result: Arc<Mutex<FakeRunResult>>,
    delay: Duration,
    aborted: Arc<AtomicBool>,
    aborts: Arc<AtomicUsize>,
}

impl RecordingSession {
    pub fn was_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl AgentSession for RecordingSession {
    fn id(&self) -> &str {
        &self.id
    }

    async fn run(&self, prompt: &str) -> Result<SessionOutcome, AgentError> {
        self.run_prompts
            .lock()
            .expect("run_prompts")
            .push(prompt.to_string());
        let delay = self.delay;
        let result = {
            let guard = self.run_result.lock().expect("run_result");
            guard.clone()
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if self.aborted.load(Ordering::SeqCst) {
            return Err(AgentError::Denied(format!(
                "{} session `{}` was aborted",
                self.vendor, self.id
            )));
        }
        match result {
            FakeRunResult::Ok(outcome) => Ok(outcome),
            FakeRunResult::Err(error) => Err(error.to_agent_error(self.vendor)),
        }
    }

    async fn abort(&self) -> Result<(), AgentError> {
        self.aborted.store(true, Ordering::SeqCst);
        self.aborts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn fork(&self) -> Result<Box<dyn AgentSession>, AgentError> {
        Err(AgentError::Unsupported(
            "fake reasoning sessions are single-use".to_string(),
        ))
    }
}
