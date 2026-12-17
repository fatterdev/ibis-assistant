//! WQ-8 tier-2 A2/A7 — detected local endpoints and per-run approval usage.
//!
//! A2: `OnboardingProbe.local_endpoints` is additive (old payloads decode to
//! an empty list) and the HTTP GET onboarding payload carries the detected
//! endpoints. The pure `onboarding_with_local_endpoints` seam keeps the unit
//! test off the network.
//!
//! A7: `ApprovalRequestView` usage fields are additive, default to honest
//! zeros/`None`, and survive the settings API and the SPA asset contract.

use std::sync::{Arc, Mutex, RwLock};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ibis_agents::AgentRegistry;
use ibis_core::config::default_config;
use ibis_settings::{
    settings_api_router_with_hooks, settings_ui_router, ApprovalRequestView, ApprovalService,
    OnboardingProbe,
};
use serde_json::json;
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// A2 — detected local endpoints
// ---------------------------------------------------------------------------

#[test]
fn onboarding_probe_local_endpoints_are_backward_compatible() {
    // A payload written before A2 has no `local_endpoints`: it must decode to
    // an empty list, never an error.
    let legacy = json!({
        "ollama": true,
        "endpoints": [],
        "agents": [],
        "embedding": {"provider": "gemini", "dimensions": 768}
    });
    let probe: OnboardingProbe = serde_json::from_value(legacy).expect("legacy payload");
    assert!(probe.local_endpoints.is_empty());
    assert!(probe.ollama);
    assert_eq!(probe.embedding.dimensions, 768);
}

#[test]
fn onboarding_probe_local_endpoints_round_trip() {
    let probe = OnboardingProbe {
        ollama: true,
        local_endpoints: vec![
            "http://127.0.0.1:11434/v1".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
        ],
        ..OnboardingProbe::default()
    };
    let encoded = serde_json::to_value(&probe).expect("serialize");
    assert_eq!(
        encoded["local_endpoints"],
        json!(["http://127.0.0.1:11434/v1", "http://127.0.0.1:8080/v1"])
    );
    let decoded: OnboardingProbe = serde_json::from_value(encoded).expect("deserialize");
    assert_eq!(decoded, probe);
}

/// The pure seam populates the field deterministically (no network probes).
#[tokio::test]
async fn onboarding_with_local_endpoints_populates_the_probe() {
    let cfg = default_config();
    let registry = AgentRegistry::with_backends(Vec::new());
    let probe = ibis_settings::engine::onboarding_with_local_endpoints(
        &cfg,
        true,
        Some(768),
        Some(&registry),
        vec!["http://127.0.0.1:8080/v1".to_string()],
    )
    .await;
    assert!(probe.ollama);
    assert_eq!(
        probe.local_endpoints,
        vec!["http://127.0.0.1:8080/v1".to_string()]
    );
    assert_eq!(probe.embedding.store_dimension, Some(768));
    assert_eq!(probe.agents.len(), 6, "all built-in agent cards");
}

async fn get(router: axum::Router, path: &str) -> (StatusCode, String) {
    let response = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// The settings GET payload always includes `onboarding.local_endpoints`.
#[tokio::test]
async fn settings_get_onboarding_payload_includes_local_endpoints() {
    let mut cfg = default_config();
    // Keep the embedding probe off the network (fast connection refused).
    cfg.ai.embedding.url = "http://127.0.0.1:1".to_string();
    let lock = Arc::new(RwLock::new(cfg));
    let registry = Arc::new(AgentRegistry::with_backends(Vec::new()));
    let router =
        settings_api_router_with_hooks(lock, None, None, None, Some(registry), Some(768), None);

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/settings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let local = body["onboarding"]["local_endpoints"]
        .as_array()
        .expect("onboarding.local_endpoints is an array");
    // Detection probes real loopback ports: the value depends on the machine,
    // so only the shape is pinned here (the pure seam pins the content).
    for entry in local {
        assert!(entry
            .as_str()
            .is_some_and(|url| url.starts_with("http://127.0.0.1:")));
    }
}

// ---------------------------------------------------------------------------
// A7 — per-run usage on the Approvals screen
// ---------------------------------------------------------------------------

#[test]
fn approval_view_usage_is_backward_compatible() {
    // A payload from a server that predates A7 decodes with zero/None usage.
    let legacy = json!({
        "task_id": "t1",
        "request_id": "r1",
        "backend": "codex",
        "tool": "agent_turn",
        "args_summary": "fix it",
        "created_at_ms": 1,
        "expires_in_ms": 60000
    });
    let view: ApprovalRequestView = serde_json::from_value(legacy).expect("legacy approval");
    assert_eq!(view.usage_input_tokens, 0);
    assert_eq!(view.usage_output_tokens, 0);
    assert_eq!(view.usage_total_tokens, 0);
    assert_eq!(view.cost_usd, None);
}

#[test]
fn approval_view_usage_round_trips() {
    let view = ApprovalRequestView {
        task_id: "t1".into(),
        request_id: "r1".into(),
        backend: "codex".into(),
        tool: "agent_turn".into(),
        args_summary: "fix it".into(),
        created_at_ms: 1,
        expires_in_ms: 60_000,
        usage_input_tokens: 120,
        usage_output_tokens: 30,
        usage_total_tokens: 150,
        cost_usd: Some(0.25),
    };
    let encoded = serde_json::to_value(&view).expect("serialize");
    assert_eq!(encoded["usage_input_tokens"], 120);
    assert_eq!(encoded["usage_output_tokens"], 30);
    assert_eq!(encoded["usage_total_tokens"], 150);
    assert_eq!(encoded["cost_usd"], 0.25);
    let decoded: ApprovalRequestView = serde_json::from_value(encoded).expect("deserialize");
    assert_eq!(decoded, view);
}

#[derive(Default)]
struct FakeApprovals {
    pending: Mutex<Vec<ApprovalRequestView>>,
}

impl ApprovalService for FakeApprovals {
    fn pending(&self) -> Vec<ApprovalRequestView> {
        self.pending.lock().unwrap().clone()
    }

    fn respond(&self, _task_id: &str, _request_id: &str, _allow: bool) -> bool {
        false
    }
}

/// The Approvals GET payload exposes the run usage verbatim.
#[tokio::test]
async fn approvals_payload_includes_run_usage() {
    let fake = Arc::new(FakeApprovals::default());
    fake.pending.lock().unwrap().push(ApprovalRequestView {
        task_id: "t1".into(),
        request_id: "r1".into(),
        backend: "codex".into(),
        tool: "agent_turn".into(),
        args_summary: "fix it".into(),
        created_at_ms: 1,
        expires_in_ms: 60_000,
        usage_input_tokens: 120,
        usage_output_tokens: 30,
        usage_total_tokens: 150,
        cost_usd: None,
    });
    let cfg = Arc::new(RwLock::new(default_config()));
    let router = settings_api_router_with_hooks(
        cfg,
        None,
        None,
        None,
        None::<Arc<AgentRegistry>>,
        None,
        Some(fake),
    );

    let response = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/settings/approvals")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let pending = body["pending"].as_array().expect("pending list");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["usage_input_tokens"], 120);
    assert_eq!(pending[0]["usage_output_tokens"], 30);
    assert_eq!(pending[0]["usage_total_tokens"], 150);
    assert!(pending[0]["cost_usd"].is_null());
}

/// The SPA assets render the usage line and the detected local endpoints.
#[tokio::test]
async fn spa_assets_render_usage_and_local_endpoints() {
    let (status, js) = get(settings_ui_router(), "/app.js").await;
    assert_eq!(status, StatusCode::OK);
    for fragment in [
        "approvalUsageText",
        "usage_input_tokens",
        "usage_output_tokens",
        "usage_total_tokens",
        "cost_usd",
        "approval-usage",
        "onboarding.local_endpoints",
    ] {
        assert!(js.contains(fragment), "app.js missing {fragment}");
    }

    let (status, css) = get(settings_ui_router(), "/style.css").await;
    assert_eq!(status, StatusCode::OK);
    assert!(css.contains(".approval-usage"));
}
