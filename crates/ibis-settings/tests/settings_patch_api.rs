//! WQ-8 settings API contract tests: GET shape/masking, POST legacy + patch,
//! the frozen 400 error shape, the loopback actions and the awaited hot-reload
//! hook. No real vendor binaries are needed (the registry seam injects fakes).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use ibis_agents::testing::FakeBackend;
use ibis_agents::{AgentBackend, AgentRegistry, AgentVendor};
use ibis_core::config::{
    default_config, Config, EndpointConfig, EndpointModels, GeminiKeyConfig, Redacted,
};
use ibis_settings::{settings_api_router_with_hooks, ApplyHook};
use serde_json::json;
use tempfile::TempDir;
use tower::ServiceExt;

fn base_config(path: &str) -> Config {
    let mut cfg = default_config();
    cfg.config_path = path.to_string();
    // Fast, offline probes: no Ollama on this port, no real embedding calls.
    cfg.ai.embedding.url = "http://127.0.0.1:1".to_string();
    cfg.ai.embedding.provider = "gemini".to_string();
    cfg.ai.reasoning.provider = "none".to_string();
    cfg
}

fn fake_registry() -> Arc<AgentRegistry> {
    let claude = Arc::new(FakeBackend::new(AgentVendor::Claude)) as Arc<dyn AgentBackend>;
    let mut pi = FakeBackend::new(AgentVendor::Pi);
    pi.detection.found = false;
    pi.detection.version.clear();
    pi.detection.detail = "pi not installed".to_string();
    let pi = Arc::new(pi) as Arc<dyn AgentBackend>;
    Arc::new(AgentRegistry::with_backends(vec![claude, pi]))
}

fn valid_endpoint(_name: &str, chat: &str) -> EndpointConfig {
    EndpointConfig {
        kind: "openai_chat".to_string(),
        base_url: "https://api.example/v1".to_string(),
        api_key: Redacted::new("secret-1234".to_string()),
        models: EndpointModels {
            chat: chat.to_string(),
            embed: String::new(),
        },
        ..EndpointConfig::default()
    }
}

fn router(cfg: Config, apply: Option<ApplyHook>) -> (axum::Router, Arc<RwLock<Config>>) {
    let lock = Arc::new(RwLock::new(cfg));
    let router = settings_api_router_with_hooks(
        lock.clone(),
        None,
        None,
        apply,
        Some(fake_registry()),
        Some(768),
        None,
    );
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

/// GET keeps the legacy keys and adds the WQ-8 sections; endpoint secrets are
/// masked in both `endpoints` and the back-compat `config` copy.
#[tokio::test]
async fn get_settings_adds_registry_sections_and_masks_endpoints() {
    let dir = TempDir::new().unwrap();
    let mut cfg = base_config(&dir.path().join("config.json").display().to_string());
    let mut endpoint = valid_endpoint("masked", "chat-model");
    endpoint.headers.insert(
        "X-Auth".to_string(),
        Redacted::new("Bearer secret-1234".to_string()),
    );
    cfg.ai.endpoints.insert("masked".to_string(), endpoint);
    cfg.ai.reasoning.clouds.claude.api_key = "sk-ant-1234567890".to_string();
    let (router, _) = router(cfg, None);

    let (status, body) = send(router, "GET", "/api/v1/settings", None).await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    for key in [
        "probe",
        "summary",
        "fields",
        "config",
        "endpoints",
        "agent_backends",
        "onboarding",
        "migration",
        "diagnostics",
    ] {
        assert!(body.get(key).is_some(), "missing {key}: {body}");
    }
    let endpoints = body["endpoints"].as_array().unwrap();
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0]["name"], "masked");
    assert_eq!(endpoints[0]["api_key_masked"], "…1234");
    assert_eq!(endpoints[0]["headers"]["X-Auth"], "…1234");
    assert_eq!(endpoints[0]["available"], true);
    assert_eq!(
        body["config"]["ai"]["endpoints"]["masked"]["api_key"],
        "…1234"
    );
    assert_eq!(
        body["config"]["ai"]["reasoning"]["clouds"]["claude"]["api_key"],
        "…7890"
    );
    // All six effective agent cards are visible (fakes injected).
    assert_eq!(body["agent_backends"].as_array().unwrap().len(), 6);
    let claude = body["agent_backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|card| card["key"] == "claude")
        .expect("claude card");
    assert_eq!(claude["detection"]["found"], true);
    assert_eq!(claude["auth"]["authenticated"], true);
    let pi = body["agent_backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|card| card["key"] == "pi")
        .expect("pi card");
    assert_eq!(pi["detection"]["found"], false);
    assert!(pi["auth"].is_null());
    assert_eq!(body["onboarding"]["embedding"]["dimensions"], 768);
    assert_eq!(body["onboarding"]["embedding"]["store_dimension"], 768);
    assert!(body["diagnostics"].is_array());
}

/// Legacy POST keeps working and now reports `restart_required` + `warnings`.
#[tokio::test]
async fn post_settings_legacy_body_reports_hot_reload_fields() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.json");
    let (router, lock) = router(base_config(&path.display().to_string()), None);
    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings",
        Some(json!({
            "ai_mode": "ollama",
            "local_model": "auto",
            "use_cloud_when_no_gpu": false,
            "memory_git_store_personal_claims": "stub"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["path"], path.display().to_string());
    assert_eq!(body["restart_required"], false);
    assert!(body["warnings"].is_array());
    assert_eq!(body["diff"][0]["path"], "ai.reasoning");
    let live = lock.read().unwrap();
    assert_eq!(live.ai.reasoning.provider, "ollama");
    assert_eq!(live.memory.git_store.personal_claims, "stub");
}

/// A patch POST upserts an endpoint, writes the file, swaps the live config
/// and awaits the hot-reload hook.
#[tokio::test]
async fn post_settings_patch_awaits_hot_reload_and_diffs() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.json");
    let calls = Arc::new(AtomicUsize::new(0));
    let hook_calls = calls.clone();
    let hook: ApplyHook = Arc::new(move || {
        let hook_calls = hook_calls.clone();
        Box::pin(async move {
            hook_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    });
    let (router, lock) = router(base_config(&path.display().to_string()), Some(hook));

    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings",
        Some(json!({
            "endpoints": {
                "upsert": {
                    "fast": {
                        "kind": "openai_chat",
                        "base_url": "https://api.example/v1",
                        "api_key": "new-secret-9876",
                        "models": {"chat": "fast-model"}
                    }
                },
                "remove": []
            },
            "defaults": {
                "reasoning_provider": "fast",
                "cloud_fallback_order": ["fast"]
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["restart_required"], false);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "apply hook must be awaited"
    );
    let paths: Vec<&str> = body["diff"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"ai.endpoints.fast"), "{paths:?}");
    assert!(paths.contains(&"ai.reasoning.provider"), "{paths:?}");

    let live = lock.read().unwrap();
    assert_eq!(live.ai.endpoints["fast"].models.chat, "fast-model");
    assert_eq!(live.ai.reasoning.provider, "fast");
    let written: Config = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        written.ai.endpoints["fast"].api_key.get(),
        "new-secret-9876"
    );
}

/// A failing hot reload is reported honestly (warning + restart required), not
/// as a silent success.
#[tokio::test]
async fn post_settings_reload_failure_forces_restart_required() {
    let dir = TempDir::new().unwrap();
    let hook: ApplyHook = Arc::new(|| Box::pin(async { Err("rebuild exploded".to_string()) }));
    let (router, _) = router(
        base_config(&dir.path().join("config.json").display().to_string()),
        Some(hook),
    );
    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings",
        Some(json!({
            "defaults": {"reasoning_provider": "none"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["restart_required"], true);
    let warnings = body["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("rebuild exploded")),
        "{warnings:?}"
    );
}

/// Validation errors use the frozen `{error, errors}` shape with HTTP 400.
#[tokio::test]
async fn post_settings_invalid_patch_returns_frozen_error_shape() {
    let dir = TempDir::new().unwrap();
    let (router, _) = router(
        base_config(&dir.path().join("config.json").display().to_string()),
        None,
    );
    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings",
        Some(json!({
            "endpoints": {"upsert": {"bad": {"kind": "grpc"}}, "remove": []}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body={body}");
    assert_eq!(body["error"]["code"], "invalid_kind");
    assert_eq!(body["error"]["field"], "kind");
    assert!(!body["error"]["message"].as_str().unwrap().is_empty());
    assert!(!body["error"]["action"].as_str().unwrap().is_empty());
    assert!(!body["errors"].as_array().unwrap().is_empty());
}

/// `POST /api/v1/settings/migrate` applies the legacy migration and hot-reloads.
#[tokio::test]
async fn migrate_action_writes_endpoints() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.json");
    let mut cfg = base_config(&path.display().to_string());
    cfg.ai.reasoning.clouds.claude.api_key = "sk-ant-1234567890".to_string();
    cfg.ai.reasoning.clouds.claude.model = "claude-sonnet-4".to_string();
    let (router, lock) = router(cfg, None);

    let (status, body) = send(router, "POST", "/api/v1/settings/migrate", None).await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["restart_required"], false);
    let live = lock.read().unwrap();
    assert_eq!(
        live.ai.endpoints["claude"].kind, "anthropic_messages",
        "migration writes the endpoint"
    );
    assert_eq!(
        live.ai.endpoints["claude"].api_key.get(),
        "sk-ant-1234567890"
    );
}

/// Agent actions: unknown key 404, missing binary 409, happy paths 200, and
/// login start/status/complete/cancel round-trip.
#[tokio::test]
async fn agent_actions_404_409_and_200() {
    let dir = TempDir::new().unwrap();
    let (router, _) = router(
        base_config(&dir.path().join("config.json").display().to_string()),
        None,
    );

    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings/agents/nope/detect",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body={body}");
    assert_eq!(body["error"]["code"], "unknown_agent_backend");

    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings/agents/claude/detect",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["found"], true);
    assert_eq!(body["version"], "2.1.322");

    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings/agents/pi/detect",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["found"], false);

    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings/agents/pi/test",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "body={body}");
    assert_eq!(body["error"]["code"], "binary_missing");

    let (status, body) = send(
        router.clone(),
        "GET",
        "/api/v1/settings/agents/pi/usage",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "body={body}");

    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings/agents/claude/test",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["healthy"], true);

    let (status, body) = send(
        router.clone(),
        "GET",
        "/api/v1/settings/agents/claude/usage",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["usage"]["requests"], 1);
    assert_eq!(body["usage"]["quota"], "fake quota");

    let (status, body) = send(
        router.clone(),
        "GET",
        "/api/v1/settings/agents/claude/models",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["models"][0]["id"], "fake-model");

    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings/agents/claude/login/start",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["id"], "fake-login");
    assert_eq!(body["status"], "awaiting_code");
    assert_eq!(body["code_required"], true);

    let (status, body) = send(
        router.clone(),
        "GET",
        "/api/v1/settings/agents/claude/login/status?id=fake-login",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["id"], "fake-login");

    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings/agents/claude/login/complete",
        Some(json!({"id": "fake-login", "code": "ABCD"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["status"], "complete");

    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings/agents/claude/login/cancel",
        Some(json!({"id": "fake-login"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["ok"], true);
}

/// Actions are loopback-only: a remote peer extension is rejected with 403.
#[tokio::test]
async fn actions_reject_remote_peers() {
    let dir = TempDir::new().unwrap();
    let (router, _) = router(
        base_config(&dir.path().join("config.json").display().to_string()),
        None,
    );
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/v1/settings/agents/claude/detect")
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 5], 4444))));
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "loopback_only");
}

/// Endpoint test: unknown name 404; a live OpenAI-compatible mock 200.
#[tokio::test]
async fn endpoint_test_action_404_and_200() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .route(
            "/v1/chat/completions",
            axum::routing::post(|| async {
                axum::Json(json!({
                    "choices": [{"message": {"role": "assistant", "content": "pong"}}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                }))
            }),
        )
        .route(
            "/v1/models",
            axum::routing::get(|| async {
                axum::Json(json!({"data": [{"id": "mock-model"}, {"id": "other-model"}]}))
            }),
        );
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = TempDir::new().unwrap();
    let mut cfg = base_config(&dir.path().join("config.json").display().to_string());
    cfg.ai.endpoints.insert(
        "mock".to_string(),
        EndpointConfig {
            kind: "openai_chat".to_string(),
            base_url: format!("http://{addr}/v1"),
            api_key: Redacted::new("mock-key".to_string()),
            models: EndpointModels {
                chat: "mock-model".to_string(),
                embed: String::new(),
            },
            ..EndpointConfig::default()
        },
    );
    let (router, _) = router(cfg, None);

    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings/endpoints/test",
        Some(json!({"name": "ghost"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body={body}");
    assert_eq!(body["error"]["code"], "unknown_endpoint");

    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings/endpoints/models",
        Some(json!({"name": "mock"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    let models = body["models"].as_array().unwrap();
    assert_eq!(models.len(), 2, "body={body}");
    assert_eq!(models[0], "mock-model");

    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings/endpoints/test",
        Some(json!({"name": "mock"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["ok"], true);
    assert!(body["diagnostic"]
        .as_str()
        .unwrap()
        .contains("chat probe ok"));
}

/// GET keeps the legacy Gemini key masking and the endpoint env name visible
/// (it is a name, not a secret).
#[tokio::test]
async fn get_settings_keeps_legacy_masking_and_env_names() {
    let dir = TempDir::new().unwrap();
    let mut cfg = base_config(&dir.path().join("config.json").display().to_string());
    cfg.ai.reasoning.clouds.gemini.keys = vec![GeminiKeyConfig {
        key: "raw-secret-key".to_string(),
        ..Default::default()
    }];
    cfg.ai.endpoints.insert(
        "env".to_string(),
        EndpointConfig {
            kind: "openai_chat".to_string(),
            base_url: "https://api.example/v1".to_string(),
            api_key_env: "IBIS_TEST_ENV_NAME".to_string(),
            models: EndpointModels {
                chat: "m".to_string(),
                embed: String::new(),
            },
            ..EndpointConfig::default()
        },
    );
    let (router, _) = router(cfg, None);
    let (status, body) = send(router, "GET", "/api/v1/settings", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["config"]["ai"]["reasoning"]["clouds"]["gemini"]["keys"][0]["key"],
        "…-key"
    );
    assert_eq!(body["endpoints"][0]["api_key_env"], "IBIS_TEST_ENV_NAME");
    assert_eq!(body["endpoints"][0]["api_key_env_set"], false);
    assert_eq!(body["endpoints"][0]["available"], false);
    assert!(body["endpoints"][0]["diagnostic"]
        .as_str()
        .unwrap()
        .contains("IBIS_TEST_ENV_NAME"));
}
