//! WQ-14 T2.3 - `/api/v1/metrics` JSON + Prometheus contract and the
//! Settings rollup trend source.
//!
//! The health router is driven directly with `oneshot`; the fake executor
//! keeps the payload deterministic. The live DB path is covered by
//! `live_health_rollup`.

use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ibis_ai::Client;
use ibis_core::auth::Credentials;
use ibis_core::config::Config;
use ibis_core::health::{HealthAdviceState, HealthRollup, HealthTrendPoint, MetricName};
use ibis_db::executor::{Executor, QueryOutcome, Vars};
use ibis_db::value::{Object, Value};
use ibis_db::DbError;
use ibis_server::assembly;
use ibis_server::health::http;
use ibis_server::resources;
use ibis_server::sampling;
use ibis_server::state::AppState;
use serde_json::Value as JsonValue;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

fn object(pairs: Vec<(&str, Value)>) -> Value {
    let mut object = Object::new();
    for (key, value) in pairs {
        object.insert(key, value);
    }
    Value::Object(object)
}

fn rows_of(values: Vec<Value>) -> Value {
    Value::from_t(values)
}

fn sample_row(
    name: &str,
    value: f64,
    scope: &str,
    project: Option<&str>,
    labels: Option<Vec<(&str, &str)>>,
    sampled_at: &str,
) -> Value {
    let mut pairs = vec![
        ("name", Value::from_t(name)),
        ("value", Value::from_t(value)),
        ("scope", Value::from_t(scope)),
        ("sampled_at", Value::from_t(sampled_at)),
    ];
    if let Some(project) = project {
        pairs.push(("project", Value::from_t(project)));
    }
    if let Some(labels) = labels {
        let mut object = Object::new();
        for (key, value) in labels {
            object.insert(key, Value::from_t(value));
        }
        pairs.push(("labels", Value::Object(object)));
    }
    object(pairs)
}

struct MetricsFakeDb {
    samples: Vec<Value>,
    health_state: Value,
}

#[async_trait]
impl Executor for MetricsFakeDb {
    async fn execute(&self, _sql: &str) -> Result<QueryOutcome, DbError> {
        Ok(QueryOutcome::Single(Value::None))
    }

    async fn smart_query(&self, sql: &str, _vars: Vars) -> Result<QueryOutcome, DbError> {
        if sql.contains("FROM metric_sample") {
            return Ok(QueryOutcome::Single(rows_of(self.samples.clone())));
        }
        if sql.contains("FROM system:health") {
            return Ok(QueryOutcome::Single(rows_of(vec![object(vec![(
                "health_state",
                self.health_state.clone(),
            )])])));
        }
        if sql.contains("RETURN 1") {
            return Ok(QueryOutcome::Single(Value::from_t(1)));
        }
        Ok(QueryOutcome::Single(Value::None))
    }
}

fn fake_db(samples: Vec<Value>, health_state: Value) -> Option<Arc<dyn Executor>> {
    Some(Arc::new(MetricsFakeDb {
        samples,
        health_state,
    }) as Arc<dyn Executor>)
}

async fn test_state(db: Option<Arc<dyn Executor>>) -> Arc<AppState> {
    let cfg = Arc::new(Config::default());
    let ticket = assembly::assemble_ticketing(None).await.0;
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

fn authed(uri: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .extension(Credentials::default())
        .body(Body::empty())
        .expect("request")
}

async fn json_body(response: axum::response::Response) -> JsonValue {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).expect("JSON body")
}

async fn text_body(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    String::from_utf8(bytes.to_vec()).expect("utf-8 body")
}

fn samples() -> Vec<Value> {
    // The query is `ORDER BY sampled_at DESC`; the reader reverses it. Return
    // the newest row first to mimic the real executor.
    vec![
        sample_row(
            "runtime.db.latency_ms",
            12.5,
            "global",
            None,
            None,
            "2026-11-30T10:00:01Z",
        ),
        sample_row(
            "memory.current.count",
            7.0,
            "project",
            Some("ibis-assistant"),
            Some(vec![("kind", "fact"), ("query", "secret-marker")]),
            "2026-11-30T10:00:00Z",
        ),
    ]
}

fn rollup_state() -> Value {
    let mut rollup = HealthRollup {
        generated_at: "2026-11-30T00:00:00Z".into(),
        day: "2026-11-30".into(),
        window_days: 30,
        ..Default::default()
    };
    rollup.trend.insert(
        MetricName::MemoryCurrentCount,
        vec![
            HealthTrendPoint {
                day: "2026-11-29".into(),
                count: 96,
                mean: 6.0,
                min: 5.0,
                max: 8.0,
            },
            HealthTrendPoint {
                day: "2026-11-30".into(),
                count: 48,
                mean: 7.0,
                min: 6.0,
                max: 9.0,
            },
        ],
    );
    let state = HealthAdviceState {
        dry_run: false,
        rules: Default::default(),
        rollup: Some(rollup),
    };
    let json = serde_json::to_value(state).expect("state json");
    ibis_db::value::json_to_value(&json)
}

#[tokio::test]
async fn metrics_routes_require_a_trusted_peer_and_keep_health_public() {
    let state = test_state(fake_db(samples(), rollup_state())).await;
    let app = http::router(state);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "liveness stays public");

    let response = app.oneshot(authed("/api/v1/metrics")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn metrics_json_payload_is_stable_and_content_free() {
    let state = test_state(fake_db(samples(), rollup_state())).await;
    let response = http::router(state)
        .oneshot(authed("/api/v1/metrics?since=1h&limit=10"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["count"], 2, "{body}");
    assert!(body["generated_at"].as_str().unwrap().len() >= 20);
    assert_eq!(body["samples"][0]["name"], "memory.current.count");
    assert_eq!(body["samples"][0]["unit"], "count");
    assert_eq!(body["samples"][0]["scope"], "project");
    assert_eq!(body["samples"][0]["project"], "ibis-assistant");
    assert_eq!(body["samples"][0]["labels"]["kind"], "fact");
    assert_eq!(body["samples"][1]["name"], "runtime.db.latency_ms");
    assert_eq!(body["samples"][1]["unit"], "ms");
    assert_eq!(body["samples"][1]["scope"], "global");
    assert!(
        body["samples"][1].get("project").is_none(),
        "no project field for a global sample: {body}"
    );
    let rendered = body.to_string();
    assert!(!rendered.contains("secret-marker"), "unknown label leaked");
    assert!(!rendered.contains("query"));
}

#[tokio::test]
async fn metrics_prometheus_payload_is_stable() {
    let state = test_state(fake_db(samples(), rollup_state())).await;
    let response = http::router(state)
        .oneshot(authed("/api/v1/metrics?format=prometheus&since=1h"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("text/plain; version=0.0.4; charset=utf-8")
    );
    let body = text_body(response).await;
    assert_eq!(
        body,
        "# HELP ibis_memory_current_count Ibis memory.current.count (count).\n\
         # TYPE ibis_memory_current_count gauge\n\
         ibis_memory_current_count{scope=\"project\",project=\"ibis-assistant\",kind=\"fact\"} 7\n\
         # HELP ibis_runtime_db_latency_ms Ibis runtime.db.latency_ms (ms).\n\
         # TYPE ibis_runtime_db_latency_ms gauge\n\
         ibis_runtime_db_latency_ms{scope=\"global\"} 12.5\n"
    );
    assert!(!body.contains("secret-marker"));
}

#[tokio::test]
async fn metrics_reject_invalid_filters() {
    let state = test_state(fake_db(samples(), rollup_state())).await;
    let app = http::router(state);
    for (uri, code) in [
        ("/api/v1/metrics?format=csv", "invalid_format"),
        ("/api/v1/metrics?name=nope", "invalid_metric"),
        ("/api/v1/metrics?scope=nope", "invalid_scope"),
        ("/api/v1/metrics?since=nope", "invalid_since"),
    ] {
        let response = app.clone().oneshot(authed(uri)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], code, "{uri}");
    }
}

#[tokio::test]
async fn metrics_without_a_database_are_empty_with_a_warning() {
    let state = test_state(None).await;
    let response = http::router(state)
        .oneshot(authed("/api/v1/metrics?format=json"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["count"], 0);
    assert!(body["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning == "database not connected"));

    let state = test_state(None).await;
    let response = http::router(state)
        .oneshot(authed("/api/v1/metrics?format=prometheus"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(text_body(response).await, "# no samples\n");
}

#[tokio::test]
async fn trend_can_read_the_bounded_rollup_series() {
    let state = test_state(fake_db(samples(), rollup_state())).await;
    let response = http::router(state)
        .oneshot(authed(
            "/api/v1/health/trend?metric=memory.current.count&source=rollup&days=7&limit=96",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["metric"], "memory.current.count");
    assert_eq!(body["unit"], "count");
    assert_eq!(body["count"], 2, "{body}");
    assert_eq!(body["points"][0]["at"], "2026-11-29");
    assert_eq!(body["points"][1]["value"], 7.0);

    let state = test_state(fake_db(samples(), rollup_state())).await;
    let response = http::router(state)
        .oneshot(authed(
            "/api/v1/health/trend?metric=memory.current.count&source=nope",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["error"]["code"], "invalid_source");
}
