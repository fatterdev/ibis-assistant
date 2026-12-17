//! Parkable login state machine shared by the vendors whose SDK exposes a
//! login flow.
//!
//! A flow is started in the background and returns immediately; the UI polls
//! `status`, submits the authorization code with `complete`, or calls
//! `cancel`. Flows are serialized per backend, time out after ten minutes, and
//! kill their vendor child on cancel/shutdown.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use crate::{AgentError, LoginFlow, LoginStatus, LOGIN_TIMEOUT};

/// Commands the UI can send to a running flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoginCommand {
    SubmitCode(String),
}

/// State shared between the adapter, the UI calls, and the driver task.
pub(crate) struct LoginShared {
    flow: Mutex<LoginFlow>,
    deadline: Instant,
    /// Internal: whether the driver consumes `SubmitCode` commands (Claude).
    /// Device-code flows display a code but complete by browser approval.
    accepts_code: AtomicBool,
    cancel_tx: watch::Sender<bool>,
    cancel_rx: watch::Receiver<bool>,
    command_tx: mpsc::UnboundedSender<LoginCommand>,
    commands: Mutex<Option<mpsc::UnboundedReceiver<LoginCommand>>>,
}

impl LoginShared {
    fn new(id: String, timeout: Duration, code_required: bool) -> Arc<Self> {
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        Arc::new(Self {
            flow: Mutex::new(LoginFlow {
                id,
                code_required,
                status: LoginStatus::Pending,
                ..LoginFlow::default()
            }),
            deadline: Instant::now() + timeout,
            accepts_code: AtomicBool::new(false),
            cancel_tx,
            cancel_rx,
            command_tx,
            commands: Mutex::new(Some(command_rx)),
        })
    }

    pub(crate) fn snapshot(&self) -> LoginFlow {
        self.flow.lock().expect("login state poisoned").clone()
    }

    /// The driver takes the command receiver exactly once.
    pub(crate) fn take_commands(&self) -> Option<mpsc::UnboundedReceiver<LoginCommand>> {
        self.commands
            .lock()
            .expect("login command state poisoned")
            .take()
    }

    pub(crate) fn send_code(&self, code: String) -> Result<(), AgentError> {
        self.command_tx
            .send(LoginCommand::SubmitCode(code))
            .map_err(|_| AgentError::Process("login flow is no longer running".to_string()))
    }

    pub(crate) fn set_code_required(&self, required: bool) {
        self.flow
            .lock()
            .expect("login state poisoned")
            .code_required = required;
    }

    pub(crate) fn code_required(&self) -> bool {
        self.flow
            .lock()
            .expect("login state poisoned")
            .code_required
    }

    pub(crate) fn set_accepts_code(&self, accepts: bool) {
        self.accepts_code.store(accepts, Ordering::Relaxed);
    }

    pub(crate) fn accepts_code(&self) -> bool {
        self.accepts_code.load(Ordering::Relaxed)
    }

    pub(crate) fn set_awaiting(
        &self,
        url: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) {
        let mut flow = self.flow.lock().expect("login state poisoned");
        if flow.status.is_terminal() {
            return;
        }
        flow.url = url.into();
        flow.code = code.into();
        flow.status = LoginStatus::AwaitingCode;
        flow.message = message.into();
    }

    pub(crate) fn set_message(&self, message: impl Into<String>) {
        let mut flow = self.flow.lock().expect("login state poisoned");
        if flow.status.is_terminal() {
            return;
        }
        flow.message = message.into();
    }

    pub(crate) fn complete(&self, message: impl Into<String>) {
        self.set_terminal(LoginStatus::Complete, message);
    }

    pub(crate) fn fail(&self, message: impl Into<String>) {
        self.set_terminal(LoginStatus::Failed, message);
    }

    pub(crate) fn cancelled_status(&self) {
        self.set_terminal(LoginStatus::Cancelled, "login cancelled");
    }

    fn set_terminal(&self, status: LoginStatus, message: impl Into<String>) {
        let mut flow = self.flow.lock().expect("login state poisoned");
        if flow.status.is_terminal() {
            return;
        }
        flow.status = status;
        flow.message = message.into();
    }

    pub(crate) fn finalize_open(&self) {
        let mut flow = self.flow.lock().expect("login state poisoned");
        if flow.status.is_terminal() {
            return;
        }
        flow.status = LoginStatus::Failed;
        flow.message = "login flow ended without a result".to_string();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        *self.cancel_rx.borrow()
    }

    pub(crate) fn cancel(&self) {
        let _ = self.cancel_tx.send(true);
    }

    pub(crate) async fn cancelled_signal(&self) {
        let mut rx = self.cancel_rx.clone();
        if *rx.borrow() {
            return;
        }
        let _ = rx.changed().await;
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(crate) fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
}

/// One serialized login slot for a backend.
pub(crate) struct LoginSlot {
    inner: Mutex<SlotInner>,
    timeout: Duration,
}

struct SlotInner {
    shared: Option<Arc<LoginShared>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl LoginSlot {
    pub(crate) fn new() -> Self {
        Self::with_timeout(LOGIN_TIMEOUT)
    }

    pub(crate) fn with_timeout(timeout: Duration) -> Self {
        Self {
            inner: Mutex::new(SlotInner {
                shared: None,
                task: None,
            }),
            timeout,
        }
    }

    /// Start a driver in the background and return the initial `Pending` flow.
    /// `code_required` describes the intended flow shape and is refined by the
    /// driver when the vendor reports the actual mode.
    pub(crate) fn start<F, Fut>(
        &self,
        code_required: bool,
        driver: F,
    ) -> Result<LoginFlow, AgentError>
    where
        F: FnOnce(Arc<LoginShared>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut inner = self.inner.lock().expect("login slot poisoned");
        if let Some(shared) = &inner.shared {
            let snapshot = shared.snapshot();
            if !snapshot.status.is_terminal() && Instant::now() < shared.deadline() {
                return Err(AgentError::Denied(format!(
                    "a login flow is already active for this backend (id `{}`)",
                    snapshot.id
                )));
            }
        }

        let shared = LoginShared::new(next_flow_id(), self.timeout, code_required);
        let initial = shared.snapshot();
        tracing::debug!(flow = %initial.id, "starting agent login flow");
        // A previous flow is terminal at this point; make sure its task is not
        // left detached.
        if let Some(previous) = inner.task.take() {
            previous.abort();
        }
        let driver_shared = Arc::clone(&shared);
        let task = tokio::spawn(async move {
            let wait = driver_shared.remaining();
            let driver_fut = driver(Arc::clone(&driver_shared));
            tokio::pin!(driver_fut);
            tokio::select! {
                _ = &mut driver_fut => {}
                _ = tokio::time::sleep(wait) => {
                    driver_shared.fail("login timed out after 10 minutes");
                }
                _ = driver_shared.cancelled_signal() => {
                    driver_shared.cancelled_status();
                }
            }
            driver_shared.finalize_open();
        });

        inner.shared = Some(shared);
        inner.task = Some(task);
        Ok(initial)
    }

    pub(crate) fn status(&self, flow_id: &str) -> Result<LoginFlow, AgentError> {
        let shared = self.active_shared()?;
        let snapshot = shared.snapshot();
        if snapshot.id != flow_id {
            return Err(AgentError::NotFound(format!(
                "login flow `{flow_id}` not found"
            )));
        }
        if !snapshot.status.is_terminal() && Instant::now() >= shared.deadline() {
            shared.fail("login timed out after 10 minutes");
        }
        Ok(shared.snapshot())
    }

    pub(crate) async fn complete(
        &self,
        flow_id: &str,
        code: &str,
    ) -> Result<LoginFlow, AgentError> {
        let shared = self.active_shared()?;
        let snapshot = shared.snapshot();
        if snapshot.id != flow_id {
            return Err(AgentError::NotFound(format!(
                "login flow `{flow_id}` not found"
            )));
        }
        if snapshot.status.is_terminal() {
            return Ok(snapshot);
        }
        if Instant::now() >= shared.deadline() {
            shared.fail("login timed out after 10 minutes");
            return Ok(shared.snapshot());
        }

        let code = code.trim();
        if shared.accepts_code() {
            if code.is_empty() {
                return Err(AgentError::Denied(
                    "authorization code is empty; paste the code shown after signing in"
                        .to_string(),
                ));
            }
            shared.send_code(code.to_string())?;
            shared.set_message("code submitted; waiting for the vendor CLI to confirm the login");
        } else if shared.code_required() {
            // Device-code flow: the code is displayed for confirmation, not
            // pasted back; completion happens on browser approval.
            shared.set_message("device code acknowledged; waiting for browser approval");
        } else {
            shared.set_message("no code submission required; approve the login in the browser");
        }

        // Parkable: wait a short while for a definitive outcome, then let the
        // caller keep polling `status`.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = shared.snapshot();
            if snapshot.status.is_terminal() || Instant::now() >= deadline {
                return Ok(snapshot);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(crate) async fn cancel(&self, flow_id: &str) -> Result<(), AgentError> {
        let task = {
            let mut inner = self.inner.lock().expect("login slot poisoned");
            let shared = inner.shared.clone().ok_or_else(|| {
                AgentError::NotFound("no login flow has been started for this backend".to_string())
            })?;
            if shared.snapshot().id != flow_id {
                return Err(AgentError::NotFound(format!(
                    "login flow `{flow_id}` not found"
                )));
            }
            if shared.snapshot().status.is_terminal() {
                return Ok(());
            }
            shared.cancel();
            shared.cancelled_status();
            inner.task.take()
        };

        if let Some(mut task) = task {
            if tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
        Ok(())
    }

    /// Cancel any in-flight flow and join its task. Idempotent.
    pub(crate) async fn shutdown(&self) {
        let (shared, task) = {
            let mut inner = self.inner.lock().expect("login slot poisoned");
            (inner.shared.take(), inner.task.take())
        };

        if let Some(shared) = shared {
            if !shared.snapshot().status.is_terminal() {
                shared.cancel();
                shared.cancelled_status();
            }
        }

        if let Some(mut task) = task {
            if tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
    }

    fn active_shared(&self) -> Result<Arc<LoginShared>, AgentError> {
        self.inner
            .lock()
            .expect("login slot poisoned")
            .shared
            .clone()
            .ok_or_else(|| {
                AgentError::NotFound("no login flow has been started for this backend".to_string())
            })
    }
}

static NEXT_FLOW: AtomicU64 = AtomicU64::new(1);

fn next_flow_id() -> String {
    format!(
        "login-{}-{}",
        std::process::id(),
        NEXT_FLOW.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn code_driver(shared: Arc<LoginShared>) {
        let mut commands = shared.take_commands().expect("command receiver");
        shared.set_code_required(true);
        shared.set_accepts_code(true);
        shared.set_awaiting(
            "https://example.test/login",
            "",
            "open the URL and paste the code",
        );
        if let Some(command) = commands.recv().await {
            match command {
                LoginCommand::SubmitCode(code) if code == "1234" => {
                    shared.complete("login complete");
                }
                LoginCommand::SubmitCode(_) => {
                    shared.fail("code rejected");
                }
            }
        }
    }

    async fn device_driver(shared: Arc<LoginShared>) {
        shared.set_code_required(true);
        shared.set_awaiting(
            "https://example.test/device",
            "ABCD-1234",
            "confirm the code in the browser",
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        shared.complete("login complete");
    }

    async fn wait_driver(shared: Arc<LoginShared>) {
        shared.set_awaiting("https://example.test/login", "ABCD-1234", "waiting");
        shared.cancelled_signal().await;
    }

    async fn hang_driver(_shared: Arc<LoginShared>) {
        std::future::pending::<()>().await;
    }

    async fn wait_for_status(slot: &LoginSlot, flow_id: &str, expected: LoginStatus) -> LoginFlow {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = slot.status(flow_id).expect("status");
                if snapshot.status == expected {
                    return snapshot;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("status transition timed out")
    }

    #[tokio::test]
    async fn start_is_immediate_and_status_reaches_awaiting_code() {
        let slot = LoginSlot::new();
        let flow = slot.start(true, code_driver).expect("start");
        assert_eq!(flow.status, LoginStatus::Pending);
        assert!(flow.code_required);
        assert!(!flow.id.is_empty());

        let flow = wait_for_status(&slot, &flow.id, LoginStatus::AwaitingCode).await;
        assert_eq!(flow.url, "https://example.test/login");
        assert!(flow.code.is_empty());
        assert!(flow.code_required);
    }

    #[tokio::test]
    async fn complete_submits_the_code_and_reaches_complete() {
        let slot = LoginSlot::new();
        let flow = slot.start(true, code_driver).expect("start");
        wait_for_status(&slot, &flow.id, LoginStatus::AwaitingCode).await;

        let flow = slot.complete(&flow.id, "1234").await.expect("complete");
        assert_eq!(flow.status, LoginStatus::Complete);
    }

    #[tokio::test]
    async fn device_code_flow_completes_without_a_pasted_code() {
        let slot = LoginSlot::new();
        let flow = slot.start(true, device_driver).expect("start");
        let flow = wait_for_status(&slot, &flow.id, LoginStatus::AwaitingCode).await;
        assert!(flow.code_required);
        assert_eq!(flow.code, "ABCD-1234");

        let flow = slot.complete(&flow.id, "").await.expect("complete");
        assert_eq!(flow.status, LoginStatus::Complete);
    }

    #[tokio::test]
    async fn rejected_code_fails_the_flow() {
        let slot = LoginSlot::new();
        let flow = slot.start(true, code_driver).expect("start");
        wait_for_status(&slot, &flow.id, LoginStatus::AwaitingCode).await;

        let flow = slot.complete(&flow.id, "9999").await.expect("complete");
        assert_eq!(flow.status, LoginStatus::Failed);
        assert!(flow.message.contains("rejected"));
    }

    #[tokio::test]
    async fn empty_code_is_denied_before_submission() {
        let slot = LoginSlot::new();
        let flow = slot.start(true, code_driver).expect("start");
        wait_for_status(&slot, &flow.id, LoginStatus::AwaitingCode).await;

        let error = slot
            .complete(&flow.id, "   ")
            .await
            .expect_err("empty code");
        assert!(matches!(error, AgentError::Denied(_)));
    }

    #[tokio::test]
    async fn cancel_transitions_to_cancelled() {
        let slot = LoginSlot::new();
        let flow = slot.start(false, wait_driver).expect("start");
        let flow = wait_for_status(&slot, &flow.id, LoginStatus::AwaitingCode).await;
        assert!(!flow.code_required);

        slot.cancel(&flow.id).await.expect("cancel");
        let flow = slot.status(&flow.id).expect("status");
        assert_eq!(flow.status, LoginStatus::Cancelled);
    }

    #[tokio::test]
    async fn flows_are_serialized_per_backend() {
        let slot = LoginSlot::new();
        let flow = slot.start(false, wait_driver).expect("start");
        let error = slot
            .start(false, wait_driver)
            .expect_err("second flow must be denied");
        assert!(matches!(error, AgentError::Denied(_)));
        slot.cancel(&flow.id).await.expect("cancel");
    }

    #[tokio::test]
    async fn timeout_fails_the_flow() {
        let slot = LoginSlot::with_timeout(Duration::from_millis(100));
        let flow = slot.start(false, hang_driver).expect("start");
        tokio::time::sleep(Duration::from_millis(250)).await;

        let flow = slot.status(&flow.id).expect("status");
        assert_eq!(flow.status, LoginStatus::Failed);
        assert!(flow.message.contains("timed out"));
    }

    #[tokio::test]
    async fn unknown_flow_id_is_not_found() {
        let slot = LoginSlot::new();
        let flow = slot.start(false, wait_driver).expect("start");
        let error = slot.status("login-does-not-exist").expect_err("unknown id");
        assert!(matches!(error, AgentError::NotFound(_)));
        slot.cancel(&flow.id).await.expect("cancel");
    }

    #[tokio::test]
    async fn shutdown_is_idempotent() {
        let slot = LoginSlot::new();
        let flow = slot.start(false, wait_driver).expect("start");
        wait_for_status(&slot, &flow.id, LoginStatus::AwaitingCode).await;

        slot.shutdown().await;
        slot.shutdown().await;
        assert!(matches!(
            slot.status(&flow.id),
            Err(AgentError::NotFound(_))
        ));
    }
}
