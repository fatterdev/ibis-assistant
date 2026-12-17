//! WQ-14 T2.2 - Settings/CLI health HTTP gate.
//!
//! Exercises the authenticated advice list/ack/dismiss/apply, the bounded
//! trend and the light probe route through the real health router (the mux
//! trust check is the `Credentials` extension). A fake executor keeps the
//! tests hermetic; the live DB path is covered by `live_health_advice_cli`.

use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ibis_ai::Client;
use ibis_core::auth::Credentials;
use ibis_core::config::Config;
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

const KEY: &str = "0123456789abcdef0123456789abcdef";

fn advice_row() -> Value {
    object(vec![
        ("rule", Value::from_t("review_backlog")),
        ("severity", Value::from_t("warn")),
        ("status", Value::from_t("open")),
        ("scope", Value::from_t("global")),
        ("dedupe_key", Value::from_t(KEY)),
        ("message", Value::from_t("63 pending, oldest 21d")),
        ("created_at", Value::from_t("2026-11-30T10:00:00Z")),
        ("updated_at", Value::from_t("2026-11-30T10:00:00Z")),
    ])
}

fn sample_row(at: &str, value: f64) -> Value {
    object(vec![
        ("name", Value::from_t("memory.current.count")),
        ("value", Value::from_t(value)),
        ("sampled_at", Value::from_t(at)),
    ])
}

struct HealthFakeDb;

#[async_trait]
impl Executor for HealthFakeDb {
    async fn execute(&self, _sql: &str) -> Result<QueryOutcome, DbError> {
        Ok(QueryOutcome::Single(Value::None))
    }

    async fn smart_query(&self, sql: &str, _vars: Vars) -> Result<QueryOutcome, DbError> {
        if sql.contains("FROM metric_sample") {
            return Ok(QueryOutcome::Single(rows_of(vec![
                sample_row("2026-11-30T10:00:00Z", 7.0),
                sample_row("2026-11-30T11:00:00Z", 9.0),
            ])));
        }
        if sql.contains("UPDATE health_advice") || sql.contains("FROM health_advice") {
            return Ok(QueryOutcome::Single(rows_of(vec![advice_row()])));
        }
        if sql.contains("RETURN 1") {
            return Ok(QueryOutcome::Single(Value::from_t(1)));
        }
        Ok(QueryOutcome::Single(Value::None))
    }
}

async fn test_state(cfg: Config, db: Option<Arc<dyn Executor>>) -> Arc<AppState> {
    let cfg = Arc::new(cfg);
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

fn authed(method: &str, uri: &str, body: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .extension(Credentials::default());
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    builder
        .body(
            body.map(|value| Body::from(value.to_string()))
                .unwrap_or_else(Body::empty),
        )
        .expect("request")
}

async fn json_body(response: axum::response::Response) -> JsonValue {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).expect("JSON body")
}

fn db() -> Option<Arc<dyn Executor>> {
    Some(Arc::new(HealthFakeDb) as Arc<dyn Executor>)
}

#[tokio::test]
async fn advice_routes_require_a_trusted_peer() {
    let state = test_state(Config::default(), db()).await;
    let app = http::router(state);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/health/advice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = app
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
}

#[tokio::test]
async fn advice_list_ack_dismiss_apply_and_trend_round_trip() {
    let state = test_state(Config::default(), db()).await;
    let app = http::router(state);

    let response = app
        .clone()
        .oneshot(authed("GET", "/api/v1/health/advice?status=open", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["count"], 1, "{body}");
    assert_eq!(body["advice_enabled"], true);
    assert_eq!(body["advice"][0]["dedupe_key"], KEY);
    assert_eq!(body["advice"][0]["rule"], "review_backlog");

    for (action, status) in [
        ("ack", "acknowledged"),
        ("dismiss", "dismissed"),
        ("apply", "applied"),
    ] {
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                &format!("/api/v1/health/advice/{KEY}/{action}"),
                Some(r#"{"note":"checked from settings"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{action}");
        let body = json_body(response).await;
        assert_eq!(body["action"], action);
        assert_eq!(body["changed"], true);
        assert_eq!(body["status"], status);
        assert_eq!(body["note"], "checked from settings");
    }

    let response = app
        .clone()
        .oneshot(authed(
            "GET",
            "/api/v1/health/trend?metric=memory.current.count&days=7&limit=96",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["metric"], "memory.current.count");
    assert_eq!(body["unit"], "count");
    assert_eq!(body["count"], 2, "{body}");
    assert_eq!(body["points"][1]["value"], 9.0);

    let response = app
        .oneshot(authed("GET", "/api/v1/health/trend?metric=nope", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn advice_actions_validate_id_and_note() {
    let state = test_state(Config::default(), db()).await;
    let app = http::router(state);

    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/health/advice/short/ack",
            Some("{}"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["error"]["code"], "invalid_id");

    let long_note = "x".repeat(501);
    let response = app
        .oneshot(authed(
            "POST",
            &format!("/api/v1/health/advice/{KEY}/apply"),
            Some(&format!(r#"{{"note":"{long_note}"}}"#)),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["error"]["code"], "invalid_note");
}

#[tokio::test]
async fn disabled_and_off_are_read_only() {
    let mut cfg = Config::default();
    cfg.health.enabled = false;
    let state = test_state(cfg, None).await;
    let app = http::router(state);

    let response = app
        .clone()
        .oneshot(authed("GET", "/api/v1/health/advice", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["count"], 0);
    assert_eq!(body["advice_enabled"], false);
    assert!(body["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning == "health.enabled=false: collector and probes are disabled"));

    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            &format!("/api/v1/health/advice/{KEY}/ack"),
            Some("{}"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = json_body(response).await;
    assert_eq!(body["error"]["code"], "disabled");

    let response = app
        .oneshot(authed("POST", "/api/v1/health/probe", Some("{}")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = json_body(response).await;
    assert_eq!(body["error"]["code"], "disabled");

    let mut cfg = Config::default();
    cfg.health.advice.mode = "off".to_string();
    let state = test_state(cfg, db()).await;
    let app = http::router(state);
    let response = app
        .clone()
        .oneshot(authed("GET", "/api/v1/health/advice", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["count"], 0);
    assert_eq!(body["advice_enabled"], false);
    assert!(body["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning == "health.advice.mode=off: advice is disabled"));

    let response = app
        .oneshot(authed(
            "POST",
            &format!("/api/v1/health/advice/{KEY}/ack"),
            Some("{}"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = json_body(response).await;
    assert_eq!(body["error"]["code"], "advice_off");
}

#[tokio::test]
async fn probe_without_a_database_is_unavailable() {
    let state = test_state(Config::default(), None).await;
    let response = http::router(state)
        .oneshot(authed("POST", "/api/v1/health/probe", Some("{}")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = json_body(response).await;
    assert_eq!(body["error"]["code"], "probe_failed");
}

#[tokio::test]
async fn report_and_trend_degrade_without_a_database() {
    let state = test_state(Config::default(), None).await;
    let app = http::router(state);
    let response = app
        .clone()
        .oneshot(authed("GET", "/api/v1/health/report", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["status"], "disabled");
    assert_eq!(body["enabled"], true);
    assert_eq!(body["advice_enabled"], true);

    let response = app
        .oneshot(authed("GET", "/api/v1/health/trend", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["count"], 0);
    assert_eq!(body["metric"], "memory.current.count");
    assert!(body["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning == "database not connected"));
}
