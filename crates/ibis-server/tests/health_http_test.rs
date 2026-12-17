//! WQ-14 T1.4 - HTTP health surface gate.
//!
//! `GET /api/v1/health` is the only unauthenticated route (cheap liveness,
//! no counts); `GET /api/v1/health/report` stays behind the loopback/credential
//! trust check. The live app is served on a free loopback port through the
//! real mux (so the auth middleware stamps `Credentials`).

use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use ibis_ai::Client;
use ibis_core::config::Config;
use ibis_httpserver::{serve, streamable_http_config};
use ibis_server::health::http;
use ibis_server::resources;
use ibis_server::sampling;
use ibis_server::state::AppState;
use ibis_server::{assembly, registry};
use rmcp::handler::server::tool::ToolRouter;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::tower::StreamableHttpService;
use rmcp::{tool, tool_handler, tool_router, RoleServer, ServerHandler};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
#[allow(dead_code)] // router is wired by the generated macros
struct TestMcp {
    router: ToolRouter<TestMcp>,
}

#[tool_router]
impl TestMcp {
    fn new() -> Self {
        Self {
            router: Self::tool_router(),
        }
    }

    #[tool(description = "stand-in for the registry")]
    fn probe(&self, _ctx: RequestContext<RoleServer>) -> String {
        "ok".to_string()
    }
}

#[tool_handler]
impl ServerHandler for TestMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::default())
            .with_server_info(Implementation::new("t", "1"))
    }
}

async fn test_state() -> Arc<AppState> {
    let cfg = Arc::new(Config {
        port: 3030,
        runtime_mode: "server".into(),
        ..Default::default()
    });
    let db: Option<Arc<dyn ibis_db::executor::Executor>> = None;
    let ticket = assembly::assemble_ticketing(db.clone()).await.0;
    let repopr = assembly::assemble_repopr(&ticket.config().clone());
    Arc::new(AppState {
        cfg: Arc::new(RwLock::new((*cfg).clone())),
        db: Arc::new(RwLock::new(db)),
        search: Arc::new(RwLock::new(Arc::new(
            ibis_search::search::SearchService::new(None, None),
        ))),
        ai: Arc::new(RwLock::new(Arc::new(Client::new(None, None, None)))),
        ticket,
        repopr,
        sessions: Mutex::new(std::collections::HashMap::new()),
        repo_ids: Arc::new(RwLock::new(std::collections::HashMap::new())),
        ingestion: Arc::new(ibis_ingest_dynamic::queue::ProjectIngestionManager::new(
            cfg.clone(),
            None,
        )),
        active_repos: vec![],
        db_process: Mutex::new(None),
        resource_subs: resources::ResourceSubscriptions::default(),
        sampling: Arc::new(sampling::SamplingSessionRegistry::new()),
        tasks: Mutex::new(None),
        task_shutdown: CancellationToken::new(),
        tool_discovery: ibis_server::tool_discovery::ToolDiscovery::new(false),
    })
}

fn app(state: Arc<AppState>) -> Router {
    let cfg = Arc::new(Config {
        port: 3030,
        runtime_mode: "server".into(),
        ..Default::default()
    });
    let mcp: StreamableHttpService<TestMcp, LocalSessionManager> = StreamableHttpService::new(
        || Ok(TestMcp::new()),
        Arc::new(LocalSessionManager::default()),
        streamable_http_config(),
    );
    ibis_httpserver::mux::handler_with_runtime(
        cfg,
        mcp,
        registry::discovery_tools(),
        None,
        None,
        Some(http::router(state)),
        None,
        None,
    )
}

#[tokio::test]
async fn health_liveness_is_public_and_report_is_trusted() {
    let state = test_state().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let server_shutdown = shutdown.clone();
    let app = app(state);
    tokio::spawn(async move {
        let _ = serve(listener, app, server_shutdown).await;
    });
    let client = reqwest::Client::new();

    let live = client
        .get(format!("http://{addr}/api/v1/health"))
        .send()
        .await
        .expect("liveness request");
    assert_eq!(live.status(), reqwest::StatusCode::OK);
    let live_json: Value = live.json().await.expect("liveness JSON");
    assert!(live_json["status"].is_string(), "{live_json}");
    assert_eq!(live_json["checks"]["db"], false);
    assert_eq!(live_json["checks"]["ai"], false);
    assert!(live_json["version"].is_string());
    assert!(live_json["uptime_secs"].is_u64());
    assert!(
        live_json.get("sections").is_none() && live_json.get("advice").is_none(),
        "liveness carries no counts/project data: {live_json}"
    );

    let report = client
        .get(format!("http://{addr}/api/v1/health/report"))
        .send()
        .await
        .expect("report request");
    assert_eq!(report.status(), reqwest::StatusCode::OK);
    let report_json: Value = report.json().await.expect("report JSON");
    assert_eq!(report_json["status"], "disabled");
    assert!(
        report_json["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning == "database not connected"),
        "{report_json}"
    );

    // The allowlist is exactly the liveness route; the report is not public.
    assert_eq!(ibis_httpserver::mux::AUTH_ALLOWLIST, ["/api/v1/health"]);
    assert!(!ibis_httpserver::mux::is_auth_allowlisted(
        "/api/v1/health/report"
    ));
    let remote = ibis_core::auth::Credentials {
        remote_untrusted: true,
        ..Default::default()
    };
    assert!(!http::report_authorized(Some(&remote)));
    assert!(http::report_authorized(Some(
        &ibis_core::auth::Credentials::default()
    )));

    shutdown.cancel();
}

#[test]
fn report_requires_credentials() {
    assert!(!http::report_authorized(None));
    let remote = ibis_core::auth::Credentials {
        remote_untrusted: true,
        ..Default::default()
    };
    assert!(!http::report_authorized(Some(&remote)));
    assert!(http::report_authorized(Some(
        &ibis_core::auth::Credentials::default()
    )));
}

#[tokio::test]
async fn system_status_tool_degrades_without_a_database() {
    let state = test_state().await;
    let mut args = serde_json::Map::new();
    args.insert("section".to_string(), Value::String("summary".into()));
    args.insert("format".to_string(), Value::String("json".into()));
    let result = ibis_server::health::surface::system_status(&state, &args)
        .await
        .expect("system_status result");
    assert_ne!(result.is_error, Some(true), "never an MCP error");
    let text = match &result.content[0] {
        rmcp::model::ContentBlock::Text(text) => text.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    let payload: Value = serde_json::from_str(&text).expect("system_status JSON");
    assert_eq!(payload["status"], "disabled");
    assert!(payload.get("summary").is_none());
    assert!(payload["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning == "database not connected"));
}

#[tokio::test]
async fn system_status_rejects_unknown_section_and_format() {
    let state = test_state().await;
    let mut args = serde_json::Map::new();
    args.insert("section".to_string(), Value::String("nope".into()));
    let result = ibis_server::health::surface::system_status(&state, &args)
        .await
        .expect("tool result");
    assert_eq!(result.is_error, Some(true));
    let mut args = serde_json::Map::new();
    args.insert("format".to_string(), Value::String("yaml".into()));
    let result = ibis_server::health::surface::system_status(&state, &args)
        .await
        .expect("tool result");
    assert_eq!(result.is_error, Some(true));
}
