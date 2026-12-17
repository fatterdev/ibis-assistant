//! Headless-browser smoke server for the embedded settings SPA (WQ-8 R8).
//!
//! This is not a browser test by itself: it serves the real embedded SPA and
//! the real settings API on an ephemeral loopback port so that
//! `scripts/settings-spa-smoke.mjs` can drive headless Chrome against it.
//!
//! Run it with:
//!
//! ```text
//! cargo test -p ibis-settings --test spa_browser_smoke -- \
//!     --ignored --nocapture serve_spa_for_browser_smoke
//! ```
//!
//! The URL is printed as `IBIS_SETTINGS_SPA_URL=...` and written to the file
//! named by `IBIS_SETTINGS_SPA_URL_FILE` (default: the platform temp dir).
//! The process serves until it is stopped.
//!
//! The deterministic, browser-free gate remains
//! `crates/ibis-settings/tests/spa_onboarding.rs`.

use std::sync::{Arc, RwLock};

use axum::extract::{Request, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{any, get};
use axum::Router;
use ibis_agents::testing::FakeBackend;
use ibis_agents::{AgentBackend, AgentRegistry, AgentVendor};
use ibis_core::config::default_config;
use ibis_settings::{settings_api_router_with_hooks, settings_ui_router};
use tempfile::TempDir;
use tower::ServiceExt as _;

fn fake_registry() -> Arc<AgentRegistry> {
    let claude = Arc::new(FakeBackend::new(AgentVendor::Claude)) as Arc<dyn AgentBackend>;
    let opencode = Arc::new(FakeBackend::new(AgentVendor::Opencode)) as Arc<dyn AgentBackend>;
    Arc::new(AgentRegistry::with_backends(vec![claude, opencode]))
}

/// Serves the UI router under `/settings/` with the prefix stripped, matching
/// the HTTP mux and the ephemeral server (a bare `nest` would 404 on the
/// trailing slash).
async fn serve_ui(State(ui): State<Router>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let rest = path
        .strip_prefix("/settings")
        .unwrap_or(&path)
        .trim_start_matches('/');
    let new_path = if rest.is_empty() {
        "/".to_string()
    } else {
        format!("/{rest}")
    };
    let new_uri = match query {
        Some(query) if !query.is_empty() => Uri::builder()
            .path_and_query(format!("{new_path}?{query}"))
            .build(),
        _ => Uri::builder().path_and_query(new_path).build(),
    };
    let (mut parts, body) = req.into_parts();
    let Ok(uri) = new_uri else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    parts.uri = uri;
    match ui.oneshot(Request::from_parts(parts, body)).await {
        Ok(response) => response,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Serves the embedded settings SPA plus the settings API on `127.0.0.1:0`
/// until the process is killed. Intended for the headless browser harness and
/// for manual inspection; never part of the default test run.
#[tokio::test]
#[ignore = "manual/CI headless browser smoke server"]
async fn serve_spa_for_browser_smoke() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.json");
    let mut cfg = default_config();
    cfg.config_path = path.display().to_string();
    // Force the first-run state: no configured provider and no enabled agent
    // backend, so the banner and guided onboarding are always exercised.
    cfg.ai.endpoints.clear();
    cfg.ai.agent_backends.clear();
    // Keep the probe deterministic and offline: no real provider is contacted.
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

    let ui = settings_ui_router();
    let app = Router::new()
        .route("/settings", get(|| async { Redirect::to("/settings/") }))
        .route("/settings/", any(serve_ui).with_state(ui.clone()))
        .route("/settings/{*rest}", any(serve_ui).with_state(ui))
        // Browsers request the favicon implicitly; answer it so the console
        // stays free of a spurious 404 during the smoke.
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
        .merge(api);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/settings/");

    let url_file = std::env::var("IBIS_SETTINGS_SPA_URL_FILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("ibis-settings-spa-smoke-url.txt"));
    if let Some(parent) = url_file.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&url_file, format!("{url}\n")).unwrap();

    println!("IBIS_SETTINGS_SPA_URL={url}");
    println!("IBIS_SETTINGS_SPA_URL_FILE={}", url_file.display());
    axum::serve(listener, app).await.unwrap();
}
