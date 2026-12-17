//! WQ-8 A1 — server-side preset action.
//!
//! `POST /api/v1/settings/preset` builds the patch with `engine::preset_patch`
//! (the same single source of truth as `ibis config fast --preset`), applies it
//! through the validated engine and returns the POST /settings response shape.
//! The SPA onboarding/defaults buttons call this endpoint instead of keeping a
//! second copy of the preset mapping.

use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use ibis_core::auth::Credentials;
use ibis_core::config::{default_config, Config};
use ibis_settings::{settings_api_router_with_hooks, settings_ui_router};
use serde_json::json;
use tempfile::TempDir;
use tower::ServiceExt;

fn base_config(path: &str) -> Config {
    let mut cfg = default_config();
    cfg.config_path = path.to_string();
    // Offline, fast probes.
    cfg.ai.embedding.url = "http://127.0.0.1:1".to_string();
    // Byok maps an empty provider to `hybrid`; keep the matrix deterministic.
    cfg.ai.reasoning.provider = String::new();
    cfg
}

fn make_router(cfg: Config) -> (axum::Router, Arc<RwLock<Config>>) {
    let lock = Arc::new(RwLock::new(cfg));
    let router =
        settings_api_router_with_hooks(lock.clone(), None, None, None, None, Some(768), None);
    (router, lock)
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

async fn get_ui(path: &str) -> (StatusCode, String) {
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
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn diff_paths(body: &serde_json::Value) -> Vec<String> {
    body["diff"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap().to_string())
        .collect()
}

/// Each preset is accepted by the action and lands the mapping the CLI wizard
/// writes.
#[tokio::test]
async fn each_preset_applies_a_valid_patch_and_diff() {
    // local-first: creates the Ollama endpoint and selects it.
    let dir = TempDir::new().unwrap();
    let (router, lock) = make_router(base_config(
        &dir.path().join("config.json").display().to_string(),
    ));
    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings/preset",
        Some(json!({"preset": "local-first"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["ok"], true);
    assert!(body["path"].is_string());
    assert!(body["restart_required"].is_boolean());
    assert!(body["warnings"].is_array());
    assert!(diff_paths(&body).contains(&"ai.endpoints.ollama-local".to_string()));
    {
        let live = lock.read().unwrap();
        assert_eq!(live.ai.endpoints["ollama-local"].kind, "ollama");
        assert_eq!(live.ai.reasoning.provider, "ollama-local");
    }

    // free-first: creates/enables the opencode free endpoint and backend.
    let dir = TempDir::new().unwrap();
    let (router, lock) = make_router(base_config(
        &dir.path().join("config.json").display().to_string(),
    ));
    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings/preset",
        Some(json!({"preset": "free-first"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    {
        let live = lock.read().unwrap();
        assert_eq!(live.ai.endpoints["opencode-free"].kind, "opencode");
        assert!(live.ai.agent_backends["opencode"].enabled);
        assert_eq!(live.ai.reasoning.provider, "opencode-free");
    }

    // subscription-first: Claude Code + Codex, both backends enabled.
    let dir = TempDir::new().unwrap();
    let (router, lock) = make_router(base_config(
        &dir.path().join("config.json").display().to_string(),
    ));
    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings/preset",
        Some(json!({"preset": "subscription-first"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    {
        let live = lock.read().unwrap();
        assert_eq!(live.ai.endpoints["claude-code"].kind, "claude_code");
        assert_eq!(live.ai.endpoints["codex"].kind, "codex");
        assert!(live.ai.agent_backends["claude"].enabled);
        assert!(live.ai.agent_backends["codex"].enabled);
        assert_eq!(live.ai.reasoning.provider, "claude-code");
    }

    // byok: no invented endpoints; the provider falls back to hybrid.
    let dir = TempDir::new().unwrap();
    let (router, lock) = make_router(base_config(
        &dir.path().join("config.json").display().to_string(),
    ));
    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings/preset",
        Some(json!({"preset": "byok"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert!(diff_paths(&body).contains(&"ai.reasoning.provider".to_string()));
    {
        let live = lock.read().unwrap();
        assert_eq!(live.ai.reasoning.provider, "hybrid");
        assert!(live.ai.endpoints.is_empty());
    }

    // custom: a valid no-op patch/diff.
    let dir = TempDir::new().unwrap();
    let (router, lock) = make_router(base_config(
        &dir.path().join("config.json").display().to_string(),
    ));
    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings/preset",
        Some(json!({"preset": "custom"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert!(diff_paths(&body).is_empty());
    let live = lock.read().unwrap();
    assert!(live.ai.endpoints.is_empty());
}

/// The action merges the SPA's explicit embedding choice; the user's endpoint
/// object wins over the preset's own upsert.
#[tokio::test]
async fn preset_action_merges_the_explicit_embedding_choice() {
    let dir = TempDir::new().unwrap();
    let (router, lock) = make_router(base_config(
        &dir.path().join("config.json").display().to_string(),
    ));
    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings/preset",
        Some(json!({
            "preset": "local-first",
            "endpoints": {
                "upsert": {
                    "ollama-local": {
                        "kind": "ollama",
                        "base_url": "http://127.0.0.1:11434",
                        "models": {"chat": "qwen2.5-coder:7b", "embed": "nomic-embed-text"},
                        "dimensions": 768,
                        "cost": "free",
                        "origin": "local"
                    }
                },
                "remove": []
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
    let live = lock.read().unwrap();
    assert_eq!(
        live.ai.endpoints["ollama-local"].models.embed, "nomic-embed-text",
        "the explicit embedding endpoint must win over the preset's upsert"
    );
    assert_eq!(live.ai.embedding.endpoint, "ollama-local");
    assert_eq!(live.ai.embedding.model, "nomic-embed-text");
    assert_eq!(live.ai.embedding.dimensions, 768);
}

/// Unknown and missing presets use the frozen 400 error shape.
#[tokio::test]
async fn unknown_preset_is_a_frozen_400() {
    let dir = TempDir::new().unwrap();
    let (router, _) = make_router(base_config(
        &dir.path().join("config.json").display().to_string(),
    ));

    for body in [json!({"preset": "bogus"}), json!({})] {
        let (status, response) = send(
            router.clone(),
            "POST",
            "/api/v1/settings/preset",
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body={response}");
        assert_eq!(response["error"]["code"], "invalid_preset");
        assert_eq!(response["error"]["field"], "preset");
        assert!(response["error"]["message"].is_string());
        assert!(response["error"]["action"].is_string());
        assert_eq!(response["errors"][0]["code"], "invalid_preset");
    }

    let (status, _) = send(router, "GET", "/api/v1/settings/preset", None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

/// The action is loopback-only like the other settings actions.
#[tokio::test]
async fn preset_action_is_loopback_only() {
    let dir = TempDir::new().unwrap();
    let (router, _) = make_router(base_config(
        &dir.path().join("config.json").display().to_string(),
    ));
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/v1/settings/preset")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"preset":"local-first"}"#))
        .unwrap();
    request.extensions_mut().insert(Credentials {
        remote_untrusted: true,
        ..Credentials::default()
    });
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "loopback_only");
}

/// The SPA no longer carries a second preset mapping: both the onboarding
/// "Apply" and the Defaults preset buttons call the action.
#[tokio::test]
async fn spa_uses_the_preset_endpoint() {
    let (status, js) = get_ui("/app.js").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        js.contains("/api/v1/settings/preset"),
        "app.js must call the preset action"
    );
    assert!(
        !js.contains("function onboardingPresetPatch"),
        "the SPA preset mapping must be server-side"
    );
    assert!(
        !js.contains("function presetOrder"),
        "the Defaults preset mapping must be server-side"
    );
}
