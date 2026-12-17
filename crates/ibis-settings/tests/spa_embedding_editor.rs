//! WQ-8 A3 — SPA legacy embedding fields + Gemini multi-key editing.
//!
//! The Embeddings screen edits the legacy `ai.embedding.provider|url|
//! auto_start|auto_update|model|dimensions` fields and the Gemini multi-key
//! pool. Secrets stay write-only: GET returns masks, the SPA sends blank keys
//! for stored rows, and the engine preserves the real secret by owner.

use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use ibis_agents::testing::FakeBackend;
use ibis_agents::{AgentBackend, AgentRegistry, AgentVendor};
use ibis_core::config::{default_config, Config};
use ibis_settings::{settings_api_router_with_hooks, settings_ui_router};
use serde_json::json;
use tempfile::TempDir;
use tower::ServiceExt;

fn fake_registry() -> Arc<AgentRegistry> {
    let claude = Arc::new(FakeBackend::new(AgentVendor::Claude)) as Arc<dyn AgentBackend>;
    Arc::new(AgentRegistry::with_backends(vec![claude]))
}

fn base_config(path: &str) -> Config {
    let mut cfg = default_config();
    cfg.config_path = path.to_string();
    cfg.ai.embedding.url = "http://127.0.0.1:1".to_string();
    cfg.ai.embedding.provider = "gemini".to_string();
    cfg.ai.reasoning.provider = "none".to_string();
    cfg
}

fn router(cfg: Config) -> (axum::Router, Arc<RwLock<Config>>) {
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

fn pool() -> serde_json::Value {
    json!([
        {
            "key": "AIza-secret-1234",
            "rpm": 15,
            "tpm": 2000,
            "rpd": 300,
            "owner": "alice",
            "allow_overage": true
        },
        {
            "key": "AIza-second-5678",
            "rpm": 5,
            "tpm": 0,
            "rpd": 0,
            "owner": "bob",
            "allow_overage": false
        }
    ])
}

/// The Embeddings screen carries the legacy fields and the key-row editor.
#[tokio::test]
async fn spa_embeddings_screen_has_legacy_and_gemini_controls() {
    let (status, html) = get_ui("/").await;
    assert_eq!(status, StatusCode::OK);
    for id in [
        "embedding-endpoint",
        "embedding-model",
        "embedding-dimensions",
        "embedding-provider",
        "embedding-url",
        "embedding-auto-start",
        "embedding-auto-update",
        "gemini-key-rows",
        "gemini-key-add",
    ] {
        assert!(html.contains(&format!("id=\"{id}\"")), "missing id {id}");
    }

    let (status, js) = get_ui("/app.js").await;
    assert_eq!(status, StatusCode::OK);
    for fragment in [
        "gemini_keys",
        "geminiKeyPool",
        "geminiKeysFromForm",
        "addGeminiKeyRow",
        "embedding-provider",
        "embedding-auto-start",
        "embedding-auto-update",
        "login_mode",
    ] {
        assert!(js.contains(fragment), "app.js missing {fragment}");
    }

    let (status, css) = get_ui("/style.css").await;
    assert_eq!(status, StatusCode::OK);
    assert!(css.contains(".key-row"));
    assert!(css.contains(".legacy-block"));
}

/// The patch round-trips through POST /settings, writes the real secrets to
/// disk and masks them in GET.
#[tokio::test]
async fn legacy_embedding_and_gemini_pool_round_trip_and_mask() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.json");
    let (router, lock) = router(base_config(&path.display().to_string()));

    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings",
        Some(json!({
            "embedding": {
                "provider": "ollama",
                "url": "http://127.0.0.1:11434",
                "auto_start": false,
                "auto_update": false,
                "model": "bge-m3",
                "dimensions": 768
            },
            "gemini_keys": {"keys": pool()}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    let paths = diff_paths(&body);
    for expected in [
        "ai.embedding.provider",
        "ai.embedding.url",
        "ai.embedding.auto_start",
        "ai.embedding.auto_update",
        "ai.embedding.model",
        "gemini_keys",
    ] {
        assert!(
            paths.contains(&expected.to_string()),
            "missing {expected}: {paths:?}"
        );
    }
    assert!(
        !serde_json::to_string(&body).unwrap().contains("AIza"),
        "the response diff leaked a secret"
    );

    {
        let live = lock.read().unwrap();
        assert_eq!(live.ai.embedding.provider, "ollama");
        assert_eq!(live.ai.embedding.url, "http://127.0.0.1:11434");
        assert!(!live.ai.embedding.auto_start);
        assert!(!live.ai.embedding.auto_update);
        assert_eq!(live.ai.embedding.model, "bge-m3");
        assert_eq!(live.ai.embedding.dimensions, 768);
        assert_eq!(live.gemini_keys.len(), 2);
        assert_eq!(live.gemini_keys[0].key, "AIza-secret-1234");
        assert_eq!(live.gemini_keys[0].rpm, 15);
        assert!(live.gemini_keys[0].allow_overage);
        assert_eq!(live.gemini_keys[0].owner, "alice");
        assert_eq!(live.ai.reasoning.keys, live.gemini_keys);
        assert_eq!(live.ai.reasoning.clouds.gemini.keys, live.gemini_keys);
    }

    let disk = std::fs::read_to_string(&path).unwrap();
    assert!(disk.contains("AIza-secret-1234"), "real key not persisted");
    assert!(!disk.contains('…'), "a mask was persisted: {disk}");

    // GET masks every copy of the pool.
    let (status, body) = send(router.clone(), "GET", "/api/v1/settings", None).await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["config"]["gemini_keys"][0]["key"], "…1234");
    assert_eq!(
        body["config"]["ai"]["reasoning"]["clouds"]["gemini"]["keys"][1]["key"],
        "…5678"
    );
    assert_eq!(body["onboarding"]["embedding"]["provider"], "ollama");

    // Round-trip the masked view exactly as the SPA does (blank key inputs
    // serialize as empty strings; the engine preserves by owner).
    let mut masked = body["config"]["gemini_keys"].clone();
    for entry in masked.as_array_mut().unwrap() {
        entry["key"] = json!("");
    }
    let (status, body) = send(
        router.clone(),
        "POST",
        "/api/v1/settings",
        Some(json!({"gemini_keys": {"keys": masked}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body={body}");
    {
        let live = lock.read().unwrap();
        assert_eq!(live.gemini_keys[0].key, "AIza-secret-1234");
        assert_eq!(live.gemini_keys[1].key, "AIza-second-5678");
    }

    // A masked key with a new owner is not silently assigned to an old key.
    let (status, body) = send(
        router,
        "POST",
        "/api/v1/settings",
        Some(json!({"gemini_keys": {"keys": [{
            "key": "…9999",
            "owner": "mallory",
            "rpm": 1
        }]}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body={body}");
    assert_eq!(body["error"]["code"], "missing_credential");
    assert_eq!(body["error"]["field"], "gemini_keys.keys[0].key");
}
