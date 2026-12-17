//! WQ-12 F2 — the plugin child's loopback MCP bridge.
//!
//! Starts the real bridge over a minimal `AppState` (no DB), proves the
//! discovery file + bearer gate, lists the full 64-tool surface through the
//! same Streamable HTTP client the CLI uses, and checks the discovery file is
//! removed on stop. The live recall/capture path is covered by the F2 live
//! evidence (it needs the embedded DB + embedding service).

use std::sync::{Arc, Mutex, RwLock};

use ibis_ai::Client;
use ibis_core::config::{Config, ProjectConfig};
use ibis_server::assembly;
use ibis_server::plugin_bridge;
use ibis_server::resources;
use ibis_server::sampling;
use ibis_server::state::AppState;
use ibis_server::tool_discovery::ToolDiscovery;
use rmcp::model::{ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::ServiceExt;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::ClientHandler;

async fn test_state() -> Arc<AppState> {
    let mut cfg = Config {
        port: 3030,
        runtime_mode: "plugin".into(),
        workspace: "C:/repos/plugin-bridge".into(),
        ..Default::default()
    };
    cfg.projects.push(ProjectConfig {
        name: "plugin-bridge".into(),
        working_repo_path: "C:/repos/plugin-bridge".into(),
        ..Default::default()
    });
    let cfg = Arc::new(cfg);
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
        task_shutdown: tokio_util::sync::CancellationToken::new(),
        tool_discovery: ToolDiscovery::new(false),
    })
}

struct TestClient;

impl ClientHandler for TestClient {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("plugin-bridge-test", "1"),
        )
    }
}

#[tokio::test]
async fn bridge_publishes_a_token_protected_loopback_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state().await;
    let bridge = plugin_bridge::start_in(dir.path().to_str().unwrap(), state, false)
        .await
        .expect("bridge starts");
    let endpoint = bridge.endpoint().clone();
    let path = bridge.path().to_string();

    assert!(endpoint.is_valid(), "invalid endpoint record: {endpoint:?}");
    assert!(std::path::Path::new(&path).exists());
    assert!(endpoint.url.starts_with("http://127.0.0.1:"));
    assert_eq!(endpoint.token.len(), 32);
    assert_eq!(endpoint.pid, std::process::id());

    // The outer bearer layer rejects unauthenticated requests before the MCP
    // handler (the status is 401, not 404/405).
    let unauthorized = reqwest::get(&endpoint.url)
        .await
        .expect("unauthenticated request")
        .status();
    assert_eq!(unauthorized, reqwest::StatusCode::UNAUTHORIZED);

    // The same transport the CLI uses, with the bridge token.
    let mut config = StreamableHttpClientTransportConfig::with_uri(endpoint.url.clone());
    config.auth_header = Some(endpoint.token.clone());
    let transport = StreamableHttpClientTransport::from_config(config);
    let client = TestClient
        .serve(transport)
        .await
        .expect("initialize with the bridge token");
    let tools = client
        .list_tools(Default::default())
        .await
        .expect("tools/list through the bridge");
    // The unconfigured ticketing group stays hidden, exactly like the
    // daemon's default visibility gate.
    let expected = 64 - ibis_server::registry::TICKETING_TOOLS.len();
    assert_eq!(
        tools.tools.len(),
        expected,
        "the bridge exposes the same visible surface as the daemon"
    );
    let _ = client.cancel().await;

    bridge.stop().await;
    assert!(
        !std::path::Path::new(&path).exists(),
        "stop removes the discovery file"
    );
}
