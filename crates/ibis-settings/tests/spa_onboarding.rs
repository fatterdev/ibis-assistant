//! S7 first-run onboarding smoke.
//!
//! Two layers, both without a real browser:
//! 1. the embedded SPA is served and carries the guided onboarding section,
//!    the preset/login/embedding controls and the JS that drives them;
//! 2. the exact patch shape the SPA builds (preset + embedding) is accepted by
//!    the validated settings API and lands in the live config.
//!
//! The real browser smoke is documented in the WQ-8 execution log; this test
//! is the deterministic CI gate.

use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use ibis_agents::testing::FakeBackend;
use ibis_agents::{AgentBackend, AgentRegistry, AgentVendor};
use ibis_core::config::default_config;
use ibis_settings::{settings_api_router_with_hooks, settings_ui_router};
use serde_json::json;
use tempfile::TempDir;
use tower::ServiceExt;

async fn get_ui(path: &str) -> (StatusCode, String, String) {
    let response = settings_ui_router()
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
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        content_type,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

/// The onboarding screen and its assets are embedded and served.
#[tokio::test]
async fn onboarding_section_and_assets_are_served() {
    let (status, content_type, html) = get_ui("/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "text/html; charset=utf-8");
    for id in [
        "onboarding",
        "onboarding-open",
        "onboarding-flow",
        "onboarding-detection",
        "onboarding-preset-row",
        "onboarding-agent",
        "onboarding-login-start",
        "onboarding-login-skip",
        "onboarding-login-box",
        "onboarding-embedding-mode",
        "onboarding-embedding-endpoint",
        "onboarding-embedding-model",
        "onboarding-embedding-dimensions",
        "onboarding-summary",
        "onboarding-apply",
        "onboarding-apply-status",
    ] {
        assert!(html.contains(&format!("id=\"{id}\"")), "missing id {id}");
    }
    for preset in [
        "local-first",
        "free-first",
        "subscription-first",
        "byok",
        "custom",
    ] {
        assert!(
            html.contains(&format!("data-onboarding-preset=\"{preset}\"")),
            "missing preset button {preset}"
        );
    }

    let (status, content_type, js) = get_ui("/app.js").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "text/javascript; charset=utf-8");
    for fragment in [
        "onboardingEmbeddingSelection",
        "syncOnboardingEmbedding",
        "onboarding-apply",
        "/api/v1/settings/preset",
        "/api/v1/settings/agents/",
        "login/start",
        "/api/v1/settings/endpoints/test",
        "post(\"/api/v1/settings\"",
    ] {
        assert!(js.contains(fragment), "app.js missing {fragment}");
    }

    let (status, content_type, css) = get_ui("/style.css").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "text/css; charset=utf-8");
    assert!(css.contains(".onboarding-step"));
    assert!(css.contains(".detection-item"));
}

fn fake_registry() -> Arc<AgentRegistry> {
    let claude = Arc::new(FakeBackend::new(AgentVendor::Claude)) as Arc<dyn AgentBackend>;
    let opencode = Arc::new(FakeBackend::new(AgentVendor::Opencode)) as Arc<dyn AgentBackend>;
    Arc::new(AgentRegistry::with_backends(vec![claude, opencode]))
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

/// GET exposes the onboarding probe; the SPA's local-first patch (preset +
/// embeddings) is accepted by the engine and lands in the live config.
#[tokio::test]
async fn onboarding_get_and_local_first_patch_round_trip() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.json");
    let mut cfg = default_config();
    cfg.config_path = path.display().to_string();
    cfg.ai.embedding.url = "http://127.0.0.1:1".to_string();
    cfg.ai.embedding.provider = "gemini".to_string();
    cfg.ai.reasoning.provider = "none".to_string();
    let lock = Arc::new(RwLock::new(cfg));
    let router = settings_api_router_with_hooks(
        lock.clone(),
        None,
        None,
        None,
        Some(fake_registry()),
        Some(768),
        None,
    );

    let (status, body) = send(router.clone(), "GET", "/api/v1/settings", None).await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    let onboarding = &body["onboarding"];
    assert_eq!(onboarding["ollama"], false);
    assert!(onboarding["endpoints"].is_array());
    assert!(onboarding["agents"].is_array());
    assert_eq!(onboarding["embedding"]["dimensions"], 768);
    assert_eq!(onboarding["embedding"]["store_dimension"], 768);

    // Mirrors the SPA's `onboardingPresetPatch("local-first")` plus the
    // explicit Ollama embedding path.
    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings",
        Some(json!({
            "endpoints": {
                "upsert": {
                    "ollama-local": {
                        "kind": "ollama",
                        "base_url": "http://127.0.0.1:11434",
                        "models": {"chat": "qwen2.5-coder:7b", "embed": ""},
                        "cost": "free",
                        "origin": "local"
                    }
                },
                "remove": []
            },
            "defaults": {
                "reasoning_provider": "ollama-local",
                "cloud_fallback_order": ["ollama-local"]
            },
            "embedding": {
                "endpoint": "ollama-local",
                "model": "nomic-embed-text",
                "dimensions": 768
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["restart_required"], false);
    let paths: Vec<&str> = body["diff"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"ai.endpoints.ollama-local"), "{paths:?}");
    assert!(paths.contains(&"ai.reasoning.provider"), "{paths:?}");

    let live = lock.read().unwrap();
    assert_eq!(live.ai.endpoints["ollama-local"].kind, "ollama");
    assert_eq!(live.ai.reasoning.provider, "ollama-local");
    assert_eq!(
        live.ai.reasoning.routing.cloud_fallback_order,
        vec!["ollama-local".to_string()]
    );
    assert_eq!(live.ai.embedding.endpoint, "ollama-local");
    assert_eq!(live.ai.embedding.model, "nomic-embed-text");
    assert_eq!(live.ai.embedding.dimensions, 768);
}

/// The SPA's free-first patch enables the opencode backend through the same
/// validated engine (agent upsert + endpoint + defaults).
#[tokio::test]
async fn onboarding_free_first_patch_enables_backend() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.json");
    let mut cfg = default_config();
    cfg.config_path = path.display().to_string();
    cfg.ai.embedding.url = "http://127.0.0.1:1".to_string();
    cfg.ai.embedding.provider = "gemini".to_string();
    cfg.ai.reasoning.provider = "none".to_string();
    let lock = Arc::new(RwLock::new(cfg));
    let router = settings_api_router_with_hooks(
        lock.clone(),
        None,
        None,
        None,
        Some(fake_registry()),
        Some(768),
        None,
    );

    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings",
        Some(json!({
            "endpoints": {
                "upsert": {
                    "opencode-free": {
                        "kind": "opencode",
                        "backend": "opencode",
                        "models": {"chat": "opencode/kimi-k2.5-free", "embed": ""},
                        "cost": "free",
                        "origin": "cloud"
                    }
                },
                "remove": []
            },
            "agent_backends": {
                "upsert": {"opencode": {"enabled": true}},
                "remove": []
            },
            "defaults": {
                "reasoning_provider": "opencode-free",
                "cloud_fallback_order": ["opencode-free"]
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    let live = lock.read().unwrap();
    assert!(live.ai.agent_backends["opencode"].enabled);
    assert_eq!(live.ai.endpoints["opencode-free"].kind, "opencode");
    assert_eq!(live.ai.reasoning.provider, "opencode-free");
}

/// Manual browser smoke helper (not part of CI): serves the embedded SPA and
/// the settings API on 127.0.0.1:39471 until the process is stopped. Run with
/// `cargo test -p ibis-settings --test spa_onboarding -- --ignored --nocapture
/// serve_settings_for_browser_smoke`, then open
/// `http://127.0.0.1:39471/settings/` in the in-app browser.
#[tokio::test]
#[ignore = "manual browser smoke server"]
async fn serve_settings_for_browser_smoke() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.json");
    let mut cfg = default_config();
    cfg.config_path = path.display().to_string();
    cfg.ai.embedding.url = "http://127.0.0.1:1".to_string();
    cfg.ai.embedding.provider = "gemini".to_string();
    cfg.ai.reasoning.provider = "none".to_string();
    let lock = Arc::new(RwLock::new(cfg));
    let api = settings_api_router_with_hooks(
        lock,
        None,
        None,
        None,
        Some(fake_registry()),
        Some(768),
        None,
    );
    let app = axum::Router::new()
        .nest("/settings", settings_ui_router())
        .merge(api);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:39471")
        .await
        .unwrap();
    let url = "http://127.0.0.1:39471/settings/";
    println!("BROWSER_SMOKE_URL={url}");
    let _ = std::fs::write(
        std::env::temp_dir().join("ibis-settings-smoke-url.txt"),
        url,
    );
    axum::serve(listener, app).await.unwrap();
}
