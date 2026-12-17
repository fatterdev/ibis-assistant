//! WQ-8 A6 — additive `login_mode` on `UsageInfo`/`LoginFlow`.
//!
//! The field is additive (`#[serde(default)]`): legacy payloads decode with an
//! empty string, the settings views mirror it, and the SPA shows it when the
//! vendor reports one. No numeric usage split is invented.

use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use ibis_agents::testing::FakeBackend;
use ibis_agents::{AgentBackend, AgentRegistry, AgentVendor, LoginFlow, LoginStatus, UsageInfo};
use ibis_core::config::default_config;
use ibis_settings::engine::{LoginFlowView, UsageView};
use ibis_settings::{settings_api_router_with_hooks, settings_ui_router};
use serde_json::json;
use tower::ServiceExt;

fn registry() -> Arc<AgentRegistry> {
    let mut claude = FakeBackend::new(AgentVendor::Claude);
    claude.usage = Some(UsageInfo {
        requests: 4,
        input_tokens: 100,
        output_tokens: 50,
        quota: "team quota".to_string(),
        detail: "vendor reported".to_string(),
        login_mode: "api_key".to_string(),
    });
    claude.login_flow.login_mode = "device_code".to_string();
    Arc::new(AgentRegistry::with_backends(vec![
        Arc::new(claude) as Arc<dyn AgentBackend>
    ]))
}

fn router() -> axum::Router {
    let mut cfg = default_config();
    cfg.ai.embedding.url = "http://127.0.0.1:1".to_string();
    cfg.ai.reasoning.provider = "none".to_string();
    settings_api_router_with_hooks(
        Arc::new(RwLock::new(cfg)),
        None,
        None,
        None,
        Some(registry()),
        Some(768),
        None,
    )
}

async fn send(
    router: axum::Router,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut builder = Request::builder().method(method).uri(path);
    let request = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            builder
                .body(Body::from(serde_json::to_vec(&value).unwrap()))
                .unwrap()
        }
        None => builder.body(Body::empty()).unwrap(),
    };
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            serde_json::Value::String(String::from_utf8_lossy(&bytes).into_owned())
        })
    };
    (status, value)
}

/// Legacy payloads (written before A6) decode with the default empty mode.
#[test]
fn legacy_view_payloads_decode_with_default_login_mode() {
    let usage: UsageView = serde_json::from_value(json!({
        "requests": 2,
        "input_tokens": 10,
        "output_tokens": 5,
        "quota": "",
        "detail": ""
    }))
    .expect("legacy usage view");
    assert!(usage.login_mode.is_empty());

    let flow: LoginFlowView = serde_json::from_value(json!({
        "id": "flow-1",
        "url": "https://example.test",
        "code": "",
        "code_required": false,
        "status": "pending",
        "message": ""
    }))
    .expect("legacy login view");
    assert!(flow.login_mode.is_empty());
}

/// The views mirror the agent-layer values and round-trip.
#[test]
fn settings_views_mirror_login_mode() {
    let usage = UsageInfo {
        requests: 1,
        login_mode: "browser".to_string(),
        ..UsageInfo::default()
    };
    let view = UsageView::from(usage);
    assert_eq!(view.login_mode, "browser");
    let encoded = serde_json::to_value(&view).expect("serialize");
    assert_eq!(encoded["login_mode"], "browser");

    let flow = LoginFlow {
        id: "flow-2".to_string(),
        status: LoginStatus::AwaitingCode,
        login_mode: "device_code".to_string(),
        ..LoginFlow::default()
    };
    let view = LoginFlowView::from(flow);
    assert_eq!(view.login_mode, "device_code");
    assert_eq!(view.status, "awaiting_code");
}

/// The action routes expose the mode to the SPA.
#[tokio::test]
async fn agent_actions_expose_login_mode() {
    let (status, body) = send(
        router(),
        "GET",
        "/api/v1/settings/agents/claude/usage",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["usage"]["login_mode"], "api_key");
    assert_eq!(body["usage"]["requests"], 4);

    let (status, body) = send(
        router(),
        "POST",
        "/api/v1/settings/agents/claude/login/start",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["login_mode"], "device_code");
    assert_eq!(body["status"], "awaiting_code");
}

/// The SPA renders the mode where the vendor reports it.
#[tokio::test]
async fn spa_assets_show_login_mode() {
    let response = settings_ui_router()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/app.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let js = String::from_utf8_lossy(&bytes);
    assert!(js.contains("agent.usage.login_mode"));
    assert!(js.contains("flow.login_mode"));
}
