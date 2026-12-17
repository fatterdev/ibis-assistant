//! WQ-14 T3.1 - content-free audit.
//!
//! Marker secrets are injected through every health ingress (memory content,
//! query text, task params, a corrupt metric label, a corrupt snapshot payload
//! and a corrupt advice row). The test then scans the persisted snapshot, the
//! metric series, the advice rows, the Prometheus exposition, the MCP tool,
//! the resource, the session-start health block and the HTTP responses. None
//! of the markers may appear; the closed vocabulary stays intact.
//!
//! Live SurrealDB 4.0 sidecar: `IBIS_SPIKE_SURREAL_URL` (default
//! `ws://127.0.0.1:38000`, root/root). Skips gracefully when unreachable
//! unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use ibis_ai::Client;
use ibis_core::config::{Config, ProjectConfig};
use ibis_core::health::MetricName;
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_db::value::{json_to_value, Value as DbValue};
use ibis_httpserver::{serve, streamable_http_config};
use ibis_search::health::MetricQuery;
use ibis_server::health::{collector, http, probe, safe_error, surface};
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

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 768;

const MARKER_QUERY: &str = "secret query how do I rotate the pricing key";
const MARKER_CONTENT: &str = "secret memory body the pricing key is hunter2";
const MARKER_PATH: &str = r"C:\Users\fabio\secret\marker_path_9f3a.rs";
const MARKER_FILE: &str = "marker_file_8a4f.rs";
const MARKER_TOOL_ARG: &str = "MARKER_TOOL_ARG_2b6c";
const MARKER_ACTION_ARG: &str = "MARKER ACTION ARG 4e5f";
const MARKER_KIND: &str = "MARKER_MEMORY_KIND_7d1e";
const DEDUPE_KEY: &str = "0123456789abcdef0123456789abcdef";

fn markers() -> [&'static str; 7] {
    [
        MARKER_QUERY,
        MARKER_CONTENT,
        MARKER_PATH,
        MARKER_FILE,
        MARKER_TOOL_ARG,
        MARKER_ACTION_ARG,
        MARKER_KIND,
    ]
}

fn assert_absent(label: &str, text: &str) {
    for marker in markers() {
        assert!(
            !text.contains(marker),
            "{label} leaked marker {marker:?}:\n{text}"
        );
    }
}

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

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t31_content_{}", uuid::Uuid::new_v4().simple());
    let exec = match SurrealDbExecutor::connect(&url, NS, &db_name, "root", "root").await {
        Ok(exec) => exec,
        Err(err) => {
            if std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1") {
                panic!("IBIS_LIVE_REQUIRED=1 but SurrealDB is unreachable: {err}");
            }
            eprintln!("live: SurrealDB not reachable ({err}), skipping");
            return None;
        }
    };
    let exec = Arc::new(exec) as Arc<dyn Executor>;
    schema::init_schema_with_dimension(exec.as_ref(), DIM)
        .await
        .expect("init schema");
    Some((exec, db_name))
}

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

async fn test_state(exec: Arc<dyn Executor>) -> Arc<AppState> {
    let mut cfg = Config {
        port: 3030,
        runtime_mode: "server".into(),
        ..Default::default()
    };
    cfg.projects.push(ProjectConfig {
        name: "ibis-assistant".to_string(),
        working_repo_path: String::new(),
        ..Default::default()
    });
    cfg.health.advice.mode = "advise".to_string();
    cfg.health.notify.resource = false;
    let cfg = Arc::new(cfg);
    let db: Option<Arc<dyn Executor>> = Some(exec);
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
    let cfg = state.config();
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

async fn seed_markers(db: &dyn Executor) {
    // 60 pending memories: the content/title markers must never reach health.
    for index in 0..60 {
        let mut vars = Vars::new();
        vars.insert(
            "title".to_string(),
            DbValue::from_t(format!("{MARKER_QUERY} #{index}")),
        );
        vars.insert(
            "content".to_string(),
            DbValue::from_t(format!("{MARKER_CONTENT} #{index}")),
        );
        db.smart_query(
            "CREATE memory SET kind = 'fact', title = $title, content = $content, \
             status = 'current', visibility = 'team', \
             details = { review: 'pending' }, created_at = time::now() - 20d;",
            vars,
        )
        .await
        .expect("seed memory");
    }

    // A stuck task whose params/error carry the same markers; the probes read
    // counts only, never the params/error.
    let mut vars = Vars::new();
    vars.insert(
        "params".to_string(),
        json_to_value(&serde_json::json!({
            "query": MARKER_QUERY,
            "path": MARKER_PATH,
            "file": MARKER_FILE,
        })),
    );
    vars.insert("error".to_string(), DbValue::from_t(MARKER_CONTENT));
    db.smart_query(
        "CREATE task SET kind = 'ingest_code', status = 'queued', \
         params = $params, error = $error, created_at = time::now() - 2h;",
        vars,
    )
    .await
    .expect("seed task");

    // A corrupt metric row: unsafe project + known/unknown label values.
    let mut vars = Vars::new();
    vars.insert(
        "project".to_string(),
        DbValue::from_t(MARKER_PATH.to_string()),
    );
    vars.insert(
        "labels".to_string(),
        json_to_value(&serde_json::json!({
            "kind": MARKER_KIND,
            "query": MARKER_QUERY,
            "tool": MARKER_FILE,
        })),
    );
    db.smart_query(
        "CREATE metric_sample SET name = 'memory.by_kind.count', value = 1.0, \
         unit = 'count', scope = 'project', project = $project, labels = $labels, \
         sampled_at = time::now();",
        vars,
    )
    .await
    .expect("seed corrupt metric");

    // A corrupt snapshot: extra free-form fields, unsafe project, marker
    // labels and path/query warnings. The typed reader must drop/redact them.
    let payload = serde_json::json!({
        "schema_version": 1,
        "generated_at": "2026-11-30T10:00:00Z",
        "scope": "global",
        "project": MARKER_PATH,
        "status": "degraded",
        "version": "0.3.0",
        "role": "all",
        "uptime_secs": 1,
        "sections": {
            "memory": [{
                "name": "memory.current.count",
                "value": 1.0,
                "unit": "count",
                "scope": "project",
                "project": MARKER_PATH,
                "labels": { "kind": MARKER_KIND },
                "sampled_at": "2026-11-30T10:00:00Z"
            }]
        },
        "warnings": [
            format!("db ping failed at {MARKER_PATH}"),
            format!("query: {MARKER_QUERY}")
        ],
        "query": MARKER_QUERY,
        "content": MARKER_CONTENT,
        "path": MARKER_PATH,
        "file": MARKER_FILE,
        "args": { "q": MARKER_QUERY }
    });
    let mut vars = Vars::new();
    vars.insert("payload".to_string(), json_to_value(&payload));
    vars.insert(
        "project".to_string(),
        DbValue::from_t(MARKER_PATH.to_string()),
    );
    vars.insert(
        "warnings".to_string(),
        DbValue::from_t(vec![
            DbValue::from_t(format!("db ping failed at {MARKER_PATH}")),
            DbValue::from_t(format!("query: {MARKER_QUERY}")),
        ]),
    );
    db.smart_query(
        "CREATE health_snapshot SET schema_version = 1, generated_at = time::now(), \
         scope = 'global', project = $project, status = 'degraded', version = '0.3.0', \
         role = 'all', uptime_secs = 1, payload = $payload, warnings = $warnings;",
        vars,
    )
    .await
    .expect("seed corrupt snapshot");
}

/// Seeded after the real advice evaluation so the evaluator never sees a
/// foreign record id for a dedupe key. The reader must sanitize these rows.
async fn seed_corrupt_advice(db: &dyn Executor) {
    let action = serde_json::json!({
        "kind": "manual",
        "tool": MARKER_ACTION_ARG,
        "command": format!("{MARKER_PATH} --flag"),
        "args": { "q": MARKER_QUERY, "action": "list" }
    });
    let evidence = serde_json::json!({
        "memory.current.count": 1.0,
        "query.text": 1.0
    });
    for (scope, project, dedupe, severity) in [
        ("project", Some(MARKER_PATH), DEDUPE_KEY, "error"),
        ("global", None, "fedcba9876543210fedcba9876543210", "error"),
    ] {
        let mut vars = Vars::new();
        vars.insert("scope".to_string(), DbValue::from_t(scope));
        vars.insert(
            "project".to_string(),
            project.map(DbValue::from_t).unwrap_or(DbValue::None),
        );
        vars.insert("dedupe".to_string(), DbValue::from_t(dedupe));
        vars.insert("severity".to_string(), DbValue::from_t(severity));
        vars.insert(
            "message".to_string(),
            DbValue::from_t(format!("query: {MARKER_QUERY} at {MARKER_PATH}")),
        );
        vars.insert("evidence".to_string(), json_to_value(&evidence));
        vars.insert("action".to_string(), json_to_value(&action));
        db.smart_query(
            "CREATE health_advice SET rule = 'review_backlog', severity = $severity, \
             status = 'open', scope = $scope, project = $project, dedupe_key = $dedupe, \
             evidence = $evidence, message = $message, action = $action, \
             created_at = time::now(), updated_at = time::now();",
            vars,
        )
        .await
        .expect("seed corrupt advice");
    }
}

#[tokio::test]
async fn marker_secrets_never_reach_health_surfaces() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    seed_markers(exec.as_ref()).await;

    // The corrupt snapshot/advice read path sanitizes before any surface.
    let corrupt_snapshot = ibis_search::health::latest_snapshot(exec.as_ref(), None)
        .await
        .expect("read corrupt snapshot")
        .expect("corrupt snapshot present");
    assert_absent(
        "corrupt snapshot",
        &serde_json::to_string(&corrupt_snapshot).expect("serialize"),
    );
    let corrupt_advice = ibis_search::health::all_advice(exec.as_ref(), true, 50)
        .await
        .expect("read corrupt advice");
    assert_absent(
        "corrupt advice",
        &serde_json::to_string(&corrupt_advice).expect("serialize"),
    );

    let state = test_state(exec.clone()).await;
    let cfg = state.config();
    let target = probe::ProbeTarget {
        url: std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string()),
        ns: NS.to_string(),
        db: db_name.clone(),
        user: "root".to_string(),
        pass: "root".to_string(),
        timeout_ms: 2_000,
    };

    // A real full probe over the marker-laden estate, then the collector write
    // and the advice evaluation. The probe reads counts, never memory/task
    // content.
    let mut snapshot = probe::collect_snapshot(&cfg, &target, None, Some(exec.as_ref())).await;
    ibis_server::health::advice::append_growth_delta(exec.as_ref(), &mut snapshot)
        .await
        .expect("growth delta");
    collector::persist_snapshot(exec.as_ref(), &snapshot, true)
        .await
        .expect("persist snapshot");
    ibis_server::health::advice::evaluate_and_persist(exec.as_ref(), &cfg.health, &snapshot)
        .await
        .expect("advice evaluation");
    seed_corrupt_advice(exec.as_ref()).await;

    let latest = ibis_search::health::latest_snapshot(exec.as_ref(), None)
        .await
        .expect("latest snapshot")
        .expect("snapshot");
    assert_absent(
        "persisted snapshot",
        &serde_json::to_string(&latest).expect("serialize"),
    );
    let advice = ibis_search::health::list_advice(
        exec.as_ref(),
        &ibis_search::health::AdviceQuery {
            status: Some(ibis_core::health::AdviceStatus::Open),
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .expect("advice");
    assert_absent(
        "advice rows",
        &serde_json::to_string(&advice).expect("serialize"),
    );
    let samples = ibis_search::health::metric_samples(
        exec.as_ref(),
        &MetricQuery {
            since_secs: 30 * 86_400,
            limit: 5_000,
            ..Default::default()
        },
    )
    .await
    .expect("metric samples");
    assert_absent(
        "metric samples",
        &serde_json::to_string(&samples).expect("serialize"),
    );

    // MCP tool: a valid project is echoed (a configured known name); an
    // arbitrary tool argument is rejected without echoing it.
    let mut args = serde_json::Map::new();
    args.insert("section".to_string(), Value::String("all".into()));
    args.insert("format".to_string(), Value::String("json".into()));
    let result = surface::system_status(&state, &args)
        .await
        .expect("system_status");
    let text = match &result.content[0] {
        rmcp::model::ContentBlock::Text(text) => text.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert_absent("system_status", &text);

    let mut args = serde_json::Map::new();
    args.insert(
        "project_name".to_string(),
        Value::String(MARKER_TOOL_ARG.into()),
    );
    let result = surface::system_status(&state, &args)
        .await
        .expect("system_status marker project");
    let text = match &result.content[0] {
        rmcp::model::ContentBlock::Text(text) => text.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert_eq!(result.is_error, Some(true), "unknown project is an error");
    assert_absent("system_status marker project", &text);

    let mut args = serde_json::Map::new();
    args.insert(
        "project_name".to_string(),
        Value::String("ibis-assistant".into()),
    );
    let result = surface::system_status(&state, &args)
        .await
        .expect("system_status known project");
    let text = match &result.content[0] {
        rmcp::model::ContentBlock::Text(text) => text.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert_absent("system_status known project", &text);

    // Resource: global and an unsafe project URI (falls back to global with a
    // stable warning; never echoes the path).
    let uri = resources::parse_uri("ibis://health").expect("health uri");
    let body = resources::read_parsed(
        &state,
        &ibis_search::ActorContext::LOCAL,
        &ibis_ticketing::AuthContext::default(),
        &uri,
    )
    .await
    .expect("read health resource");
    assert_absent("health resource", &body.content);
    let uri = resources::parse_uri(&format!("ibis://health/{MARKER_PATH}")).expect("project uri");
    let body = resources::read_parsed(
        &state,
        &ibis_search::ActorContext::LOCAL,
        &ibis_ticketing::AuthContext::default(),
        &uri,
    )
    .await
    .expect("read project health resource");
    assert_absent("project health resource", &body.content);

    // Session-start: only the health block is in scope (the memory payload is
    // not a health surface). The corrupt global advice message must be
    // sanitized before it reaches the model.
    let service = ibis_search::search::SearchService::new(Some(exec.clone()), None);
    let session = service
        .load_session_context(&ibis_search::ActorContext::LOCAL, "", "", "", "")
        .await
        .expect("session context");
    if let Some(health) = &session.health {
        assert_absent(
            "session health",
            &serde_json::to_string(health).expect("serialize"),
        );
    }

    // HTTP: the real mux (loopback trust) over the same state.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let shutdown = CancellationToken::new();
    let server_shutdown = shutdown.clone();
    let router = app(state.clone());
    tokio::spawn(async move {
        let _ = serve(listener, router, server_shutdown).await;
    });
    let client = reqwest::Client::new();
    for path in [
        "/api/v1/health",
        "/api/v1/health/report",
        "/api/v1/health/advice?status=all",
        "/api/v1/health/trend?metric=memory.current.count",
        "/api/v1/metrics?since=30d&limit=5000",
        "/api/v1/metrics?format=prometheus&since=30d&limit=5000",
    ] {
        let response = client
            .get(format!("http://{addr}{path}"))
            .send()
            .await
            .expect("http request");
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{path}");
        let body = response.text().await.expect("body");
        assert_absent(path, &body);
    }
    shutdown.cancel();

    // Logs: the error formatter redacts SQL/query bodies, paths and URLs.
    let error = format!(
        "parse error near SELECT * FROM memory WHERE content = '{MARKER_CONTENT}' at {MARKER_PATH}"
    );
    let safe = safe_error(&error);
    assert_absent("safe_error", &safe);
    assert!(safe.contains("[sql]") || safe.contains("<path>"), "{safe}");
    let error = format!("connect surrealkv://{MARKER_PATH} failed");
    let safe = safe_error(&error);
    assert_absent("safe_error url", &safe);

    // Closed vocabulary: the reader still accepts only the known metric name.
    assert!(MetricName::parse("memory.current.count").is_some());
    assert!(MetricName::parse("memory.query.text").is_none());

    drop_scratch(exec.as_ref(), &db_name).await;
}
