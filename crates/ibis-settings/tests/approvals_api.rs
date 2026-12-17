//! WQ-8 S6 — settings API for the delegated-run Approvals queue.
//!
//! The queue itself lives in `ibis-server`; these tests pin the loopback-only
//! HTTP contract the SPA consumes.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::Router;
use ibis_core::config::default_config;
use ibis_settings::{
    settings_api_router_with_hooks, ApplyHook, ApprovalRequestView, ApprovalService,
};
use tower::ServiceExt;

#[derive(Default)]
struct FakeApprovals {
    pending: Mutex<Vec<ApprovalRequestView>>,
    responses: Mutex<Vec<(String, String, bool)>>,
}

impl FakeApprovals {
    fn with_one() -> Arc<Self> {
        let fake = Arc::new(FakeApprovals::default());
        fake.pending.lock().unwrap().push(ApprovalRequestView {
            task_id: "task-1".into(),
            request_id: "req-1".into(),
            backend: "opencode".into(),
            tool: "agent_turn".into(),
            args_summary: "fix the failing test".into(),
            created_at_ms: 1,
            expires_in_ms: 60_000,
            usage_input_tokens: 0,
            usage_output_tokens: 0,
            usage_total_tokens: 0,
            cost_usd: None,
        });
        fake
    }
}

impl ApprovalService for FakeApprovals {
    fn pending(&self) -> Vec<ApprovalRequestView> {
        self.pending.lock().unwrap().clone()
    }

    fn respond(&self, task_id: &str, request_id: &str, allow: bool) -> bool {
        let mut pending = self.pending.lock().unwrap();
        let Some(index) = pending
            .iter()
            .position(|view| view.task_id == task_id && view.request_id == request_id)
        else {
            return false;
        };
        pending.remove(index);
        self.responses
            .lock()
            .unwrap()
            .push((task_id.to_string(), request_id.to_string(), allow));
        true
    }
}

fn router(approvals: Option<Arc<dyn ApprovalService>>) -> Router {
    let cfg = Arc::new(RwLock::new(default_config()));
    settings_api_router_with_hooks(cfg, None, None, None::<ApplyHook>, None, None, approvals)
}

async fn send(
    router: Router,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
    peer: Option<SocketAddr>,
) -> (StatusCode, serde_json::Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let mut request = builder
        .body(Body::from(
            body.map(|value| value.to_string()).unwrap_or_default(),
        ))
        .unwrap();
    if let Some(peer) = peer {
        request.extensions_mut().insert(ConnectInfo(peer));
    }
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(&bytes).into()))
    };
    (status, body)
}

#[tokio::test]
async fn lists_pending_approvals() {
    let fake = FakeApprovals::with_one();
    let (status, body) = send(
        router(Some(fake)),
        "GET",
        "/api/v1/settings/approvals",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["available"], true);
    assert_eq!(body["loopback_only"], true);
    let pending = body["pending"].as_array().expect("pending list");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["task_id"], "task-1");
    assert_eq!(pending[0]["request_id"], "req-1");
    assert_eq!(pending[0]["backend"], "opencode");
    assert_eq!(pending[0]["tool"], "agent_turn");
    assert_eq!(pending[0]["args_summary"], "fix the failing test");
    assert_eq!(pending[0]["expires_in_ms"], 60_000);
}

#[tokio::test]
async fn responds_allow_and_deny() {
    let fake = FakeApprovals::with_one();
    let router = router(Some(fake.clone()));
    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings/approvals/respond",
        Some(serde_json::json!({
            "task_id": "task-1",
            "request_id": "req-1",
            "allow": true
        })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["ok"], true);
    assert_eq!(
        fake.responses.lock().unwrap().as_slice(),
        &[("task-1".to_string(), "req-1".to_string(), true)]
    );

    // A second response is unknown: the request is no longer pending.
    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings/approvals/respond",
        Some(serde_json::json!({
            "task_id": "task-1",
            "request_id": "req-1",
            "allow": false
        })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body={body}");
    assert_eq!(body["error"]["code"], "unknown_approval");
}

#[tokio::test]
async fn missing_runtime_reports_unavailable_and_rejects_responses() {
    let (status, body) = send(
        router(None),
        "GET",
        "/api/v1/settings/approvals",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["available"], false);
    assert_eq!(body["pending"].as_array().map(Vec::len), Some(0));

    let (status, body) = send(
        router(None),
        "POST",
        "/api/v1/settings/approvals/respond",
        Some(serde_json::json!({
            "task_id": "t",
            "request_id": "r",
            "allow": true
        })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body={body}");
    assert_eq!(body["error"]["code"], "approvals_unavailable");
}

#[tokio::test]
async fn routes_are_loopback_only() {
    let remote = SocketAddr::from(([10, 0, 0, 7], 41000));
    let fake = FakeApprovals::with_one();
    let (status, body) = send(
        router(Some(fake.clone())),
        "GET",
        "/api/v1/settings/approvals",
        None,
        Some(remote),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "body={body}");
    assert_eq!(body["error"]["code"], "loopback_only");

    let (status, body) = send(
        router(Some(fake)),
        "POST",
        "/api/v1/settings/approvals/respond",
        Some(serde_json::json!({
            "task_id": "task-1",
            "request_id": "req-1",
            "allow": true
        })),
        Some(remote),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "body={body}");
    assert_eq!(body["error"]["code"], "loopback_only");
}

#[tokio::test]
async fn rejects_malformed_and_wrong_methods() {
    let fake = FakeApprovals::with_one();
    let (status, _) = send(
        router(Some(fake.clone())),
        "POST",
        "/api/v1/settings/approvals",
        Some(serde_json::json!({})),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);

    let (status, body) = send(
        router(Some(fake)),
        "POST",
        "/api/v1/settings/approvals/respond",
        Some(serde_json::json!({"task_id": " ", "request_id": "r", "allow": true})),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body={body}");
    assert_eq!(body["error"]["code"], "invalid_request");
}
