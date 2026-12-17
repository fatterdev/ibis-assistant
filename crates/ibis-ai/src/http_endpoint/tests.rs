use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::*;
use crate::test_support::serve;
use crate::types::{Content, GenerationConfig, Part};

fn auth(mode: AuthMode, token: &str, name: &str) -> HttpEndpointAuth {
    HttpEndpointAuth {
        mode,
        token: token.to_string(),
        name: name.to_string(),
    }
}

fn config(name: &str, kind: HttpDialectKind, base_url: &str, model: &str) -> HttpEndpointConfig {
    let mut cfg = HttpEndpointConfig::new(name, kind, base_url, model);
    cfg.timeout = Duration::from_secs(5);
    cfg
}

fn ok_json(body: Value) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(body.to_string())
        .unwrap()
        .into_response()
}

fn error_response(status: StatusCode, body: impl Into<String>) -> Response {
    Response::builder()
        .status(status)
        .body(body.into())
        .unwrap()
        .into_response()
}

struct Captured {
    path: String,
    query: String,
    headers: HeaderMap,
    body: Value,
}

async fn capture(req: Request) -> (String, String, HeaderMap, Value) {
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or_default().to_string();
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 1 << 20)
        .await
        .unwrap()
        .to_vec();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (path, query, headers, body)
}

async fn json_server(route: &str, response: Value) -> (String, Arc<Mutex<Vec<Captured>>>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let state = captured.clone();
    let app = Router::new().route(
        route,
        post(move |req: Request| {
            let captured = state.clone();
            let response = response.clone();
            async move {
                let (path, query, headers, body) = capture(req).await;
                captured.lock().unwrap().push(Captured {
                    path,
                    query,
                    headers,
                    body,
                });
                ok_json(response)
            }
        }),
    );
    (serve(app).await, captured)
}

fn header(request: &Captured, name: &str) -> String {
    request
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

fn query_value(request: &Captured, name: &str) -> Option<String> {
    request.query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        if key == name {
            Some(value.to_string())
        } else {
            None
        }
    })
}

fn chat_ok() -> Value {
    json!({"choices": [{"message": {"role": "assistant", "content": "ok"}}]})
}

#[test]
fn dialect_and_auth_names_round_trip() {
    let kinds = [
        HttpDialectKind::OpenAiChat,
        HttpDialectKind::OpenAiEmbed,
        HttpDialectKind::AnthropicMessages,
        HttpDialectKind::Gemini,
        HttpDialectKind::Ollama,
    ];
    for kind in kinds {
        assert_eq!(HttpDialectKind::parse(kind.as_str()), Some(kind));
    }
    assert_eq!(
        HttpDialectKind::OpenAiChat.default_auth_mode(),
        AuthMode::Bearer
    );
    assert_eq!(
        HttpDialectKind::AnthropicMessages.default_auth_mode(),
        AuthMode::Header
    );
    assert_eq!(HttpDialectKind::Gemini.default_auth_mode(), AuthMode::Query);
    assert_eq!(HttpDialectKind::Ollama.default_auth_mode(), AuthMode::None);
    assert_eq!(HttpDialectKind::parse("unknown"), None);

    let modes = [
        AuthMode::None,
        AuthMode::Bearer,
        AuthMode::Header,
        AuthMode::Query,
    ];
    for mode in modes {
        assert_eq!(AuthMode::parse(mode.as_str()), Some(mode));
    }
    assert_eq!(AuthMode::parse("unknown"), None);
}

#[test]
fn retryable_statuses_are_exactly_the_documented_set() {
    for status in [429, 500, 502, 503, 504] {
        assert!(is_retryable(status), "status {status} must be retryable");
    }
    for status in [400, 401, 404, 408, 501, 505] {
        assert!(!is_retryable(status), "status {status} must not retry");
    }
}

#[test]
fn default_auth_names_are_applied_when_unset() {
    assert_eq!(default_auth_name("", "x-api-key"), "x-api-key");
    assert_eq!(default_auth_name("  ", "key"), "key");
    assert_eq!(default_auth_name("x-custom", "key"), "x-custom");
}

#[test]
fn body_truncation_respects_utf8_boundaries() {
    let body = "€".repeat(1000);
    let truncated = truncate_body(body.as_bytes(), 2048);
    assert!(truncated.ends_with('…'));
    assert!(
        truncated.len() <= 2050,
        "truncated length {}",
        truncated.len()
    );
    assert!(truncated.is_char_boundary(truncated.len() - '…'.len_utf8()));
}

#[test]
fn accessors_expose_name_kind_model_and_normalized_base_url() {
    let provider = HttpEndpointProvider::new(config(
        "accessors",
        HttpDialectKind::OpenAiChat,
        "http://x/",
        "m",
    ));
    assert_eq!(provider.name(), "accessors");
    assert_eq!(provider.kind(), HttpDialectKind::OpenAiChat);
    assert_eq!(provider.model(), "m");
    assert_eq!(provider.base_url(), "http://x");
}

#[test]
fn static_header_env_placeholders_are_expanded_or_omitted() {
    let var = "IBIS_TEST_HTTP_HEADER_TOKEN_8F3A";
    std::env::set_var(var, "resolved");
    let mut cfg = config("headers", HttpDialectKind::OpenAiChat, "http://x", "m");
    cfg.headers = vec![
        ("x-test".to_string(), format!("prefix-${{{var}}}-suffix")),
        (
            "x-missing".to_string(),
            "${IBIS_TEST_HTTP_HEADER_MISSING_8F3A}".to_string(),
        ),
        ("x-static".to_string(), "visible".to_string()),
    ];
    let provider = HttpEndpointProvider::new(cfg);
    std::env::remove_var(var);
    assert_eq!(
        provider.cfg.headers,
        vec![
            ("x-test".to_string(), "prefix-resolved-suffix".to_string()),
            ("x-static".to_string(), "visible".to_string()),
        ]
    );
}

#[tokio::test]
async fn transport_errors_do_not_leak_query_tokens() {
    let mut cfg = config("gemini", HttpDialectKind::Gemini, "http://127.0.0.1:1", "m");
    cfg.auth = auth(AuthMode::Query, "super-secret-query-token", "");
    let error = HttpEndpointProvider::new(cfg)
        .generate_content(&[Content::text("x")], GenerationConfig::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(!error.contains("super-secret-query-token"), "{error}");
    assert!(error.contains("gemini"), "{error}");
}

// ---------- OpenAI chat ----------

#[tokio::test]
async fn openai_chat_wire_contract_and_usage_mapping() {
    let (base_url, captured) = json_server(
        "/chat/completions",
        json!({
            "choices": [{"message": {"role": "assistant", "content": "hi there"}}],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 3,
                "prompt_tokens_details": {"cached_tokens": 5}
            }
        }),
    )
    .await;
    let mut cfg = config(
        "together",
        HttpDialectKind::OpenAiChat,
        &base_url,
        "deepseek-v4",
    );
    cfg.auth = auth(AuthMode::Bearer, "sk-test", "");
    let provider = HttpEndpointProvider::new(cfg);
    assert!(provider.is_functional().await);

    let candidate = provider
        .generate_content(
            &[
                Content {
                    role: "model".into(),
                    parts: vec![Part { text: "ask".into() }],
                },
                Content {
                    role: String::new(),
                    parts: vec![Part { text: "q".into() }, Part { text: "r".into() }],
                },
                Content {
                    role: "system".into(),
                    parts: vec![Part { text: "sys".into() }],
                },
            ],
            GenerationConfig {
                temperature: 0.5,
                max_output_tokens: 256,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(candidate.content.role, "model");
    assert_eq!(candidate.content.parts[0].text, "hi there");
    assert_eq!(candidate.finish_reason, "STOP");
    let usage = candidate.usage_metadata.unwrap();
    assert_eq!(usage.prompt_token_count, 12);
    assert_eq!(usage.candidates_token_count, 3);
    assert_eq!(usage.total_token_count, 15);
    assert_eq!(usage.cached_content_token_count, Some(5));

    let captured = captured.lock().unwrap();
    let request = &captured[0];
    assert_eq!(request.path, "/chat/completions");
    assert_eq!(header(request, "authorization"), "Bearer sk-test");
    assert_eq!(header(request, "content-type"), "application/json");
    assert_eq!(request.body["model"], "deepseek-v4");
    assert_eq!(request.body["temperature"], 0.5);
    assert_eq!(request.body["max_tokens"], 256);
    assert_eq!(request.body["messages"][0]["role"], "assistant");
    assert_eq!(request.body["messages"][1]["role"], "user");
    assert_eq!(request.body["messages"][1]["content"], "qr");
    assert_eq!(request.body["messages"][2]["role"], "system");
}

// ---------- OpenAI embeddings ----------

#[tokio::test]
async fn openai_embed_single_string_batch_array_and_index_order() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let state = captured.clone();
    let app = Router::new().route(
        "/embeddings",
        post(move |req: Request| {
            let state = state.clone();
            async move {
                let (path, query, headers, body) = capture(req).await;
                let count = body["input"].as_array().map(Vec::len).unwrap_or(1);
                let data: Vec<Value> = (0..count)
                    .rev()
                    .map(|index| {
                        json!({
                            "embedding": [index as f64, 1.0],
                            "index": index,
                        })
                    })
                    .collect();
                state.lock().unwrap().push(Captured {
                    path,
                    query,
                    headers,
                    body,
                });
                ok_json(json!({
                    "data": data,
                    "usage": {"prompt_tokens": count, "total_tokens": count}
                }))
            }
        }),
    );
    let base_url = serve(app).await;
    let mut cfg = config(
        "embed",
        HttpDialectKind::OpenAiEmbed,
        &base_url,
        "embed-model",
    );
    cfg.auth = auth(AuthMode::Bearer, "token", "");
    let provider = HttpEndpointProvider::new(cfg);

    let single = provider.embed_text("one").await.unwrap();
    assert_eq!(single, vec![0.0, 1.0]);
    let batch = provider
        .batch_embed_text(&["a".to_string(), "b".to_string()])
        .await
        .unwrap();
    assert_eq!(batch, vec![vec![0.0, 1.0], vec![1.0, 1.0]]);

    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].path, "/embeddings");
    assert_eq!(captured[0].body["input"].as_str(), Some("one"));
    assert_eq!(captured[1].body["input"], json!(["a", "b"]));
}

#[tokio::test]
async fn openai_embed_batch_chunks_at_64() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let state = captured.clone();
    let app = Router::new().route(
        "/embeddings",
        post(move |req: Request| {
            let state = state.clone();
            async move {
                let (path, query, headers, body) = capture(req).await;
                let count = body["input"].as_array().unwrap().len();
                let data: Vec<Value> = (0..count)
                    .map(|index| json!({"embedding": [index as f64, 1.0], "index": index}))
                    .collect();
                state.lock().unwrap().push(Captured {
                    path,
                    query,
                    headers,
                    body,
                });
                ok_json(json!({"data": data}))
            }
        }),
    );
    let base_url = serve(app).await;
    let provider = HttpEndpointProvider::new(config(
        "embed",
        HttpDialectKind::OpenAiEmbed,
        &base_url,
        "embed-model",
    ));
    let texts: Vec<String> = (0..130).map(|index| format!("t{index}")).collect();
    let vectors = provider.batch_embed_text(&texts).await.unwrap();
    assert_eq!(vectors.len(), 130);
    assert_eq!(vectors[0], vec![0.0, 1.0]);
    assert_eq!(vectors[64], vec![0.0, 1.0]);
    assert_eq!(vectors[128], vec![0.0, 1.0]);

    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 3);
    assert_eq!(captured[0].body["input"].as_array().unwrap().len(), 64);
    assert_eq!(captured[1].body["input"].as_array().unwrap().len(), 64);
    assert_eq!(captured[2].body["input"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn openai_embed_probe_reports_dimensions_and_usage() {
    let (base_url, captured) = json_server(
        "/embeddings",
        json!({
            "data": [{"embedding": [0.1, 0.2], "index": 0}],
            "usage": {"prompt_tokens": 7, "total_tokens": 7}
        }),
    )
    .await;
    let provider = HttpEndpointProvider::new(config(
        "embed",
        HttpDialectKind::OpenAiEmbed,
        &base_url,
        "embed-model",
    ));
    let probe = provider.test().await.unwrap();
    assert_eq!(probe.dimensions, Some(2));
    assert!(probe.detail.contains("dimensions=2"), "{}", probe.detail);
    assert!(probe.detail.contains("prompt_tokens=7"), "{}", probe.detail);
    assert_eq!(
        captured.lock().unwrap()[0].body["input"].as_str(),
        Some("ping")
    );
}

#[tokio::test]
async fn embedding_dimension_mismatch_is_rejected() {
    let (base_url, _) = json_server(
        "/embeddings",
        json!({
            "data": [
                {"embedding": [0.1, 0.2], "index": 0},
                {"embedding": [0.1, 0.2, 0.3], "index": 1}
            ]
        }),
    )
    .await;
    let provider = HttpEndpointProvider::new(config(
        "embed",
        HttpDialectKind::OpenAiEmbed,
        &base_url,
        "embed-model",
    ));
    let error = provider
        .batch_embed_text(&["a".to_string(), "b".to_string()])
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("dimension mismatch"), "{error}");

    let (base_url, _) = json_server(
        "/embeddings",
        json!({"data": [{"embedding": [0.1, 0.2], "index": 0}]}),
    )
    .await;
    let provider = HttpEndpointProvider::new(config(
        "embed",
        HttpDialectKind::OpenAiEmbed,
        &base_url,
        "embed-model",
    ))
    .with_dimensions(Some(4));
    let error = provider.embed_text("a").await.unwrap_err().to_string();
    assert!(error.contains("configured 4"), "{error}");

    let (base_url, _) = json_server(
        "/embeddings",
        json!({"data": [{"embedding": [], "index": 0}]}),
    )
    .await;
    let provider = HttpEndpointProvider::new(config(
        "embed",
        HttpDialectKind::OpenAiEmbed,
        &base_url,
        "embed-model",
    ));
    let error = provider.embed_text("a").await.unwrap_err().to_string();
    assert!(error.contains("empty vector"), "{error}");
}

// ---------- auth and headers ----------

#[tokio::test]
async fn all_auth_modes_are_applied_to_the_request() {
    let (base_url, captured) = json_server("/chat/completions", chat_ok()).await;

    let mut cfg = config("none", HttpDialectKind::OpenAiChat, &base_url, "m");
    cfg.auth = auth(AuthMode::None, "ignored-token", "");
    HttpEndpointProvider::new(cfg)
        .generate_content(&[Content::text("x")], GenerationConfig::default())
        .await
        .unwrap();

    let mut cfg = config("bearer", HttpDialectKind::OpenAiChat, &base_url, "m");
    cfg.auth = auth(AuthMode::Bearer, "bearer-token", "");
    HttpEndpointProvider::new(cfg)
        .generate_content(&[Content::text("x")], GenerationConfig::default())
        .await
        .unwrap();

    let mut cfg = config("header", HttpDialectKind::OpenAiChat, &base_url, "m");
    cfg.auth = auth(AuthMode::Header, "header-token", "x-custom-key");
    HttpEndpointProvider::new(cfg)
        .generate_content(&[Content::text("x")], GenerationConfig::default())
        .await
        .unwrap();

    let mut cfg = config("query", HttpDialectKind::OpenAiChat, &base_url, "m");
    cfg.auth = auth(AuthMode::Query, "query-token", "");
    HttpEndpointProvider::new(cfg)
        .generate_content(&[Content::text("x")], GenerationConfig::default())
        .await
        .unwrap();

    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 4);
    assert!(header(&captured[0], "authorization").is_empty());
    assert!(query_value(&captured[0], "key").is_none());

    assert_eq!(header(&captured[1], "authorization"), "Bearer bearer-token");
    assert_eq!(header(&captured[2], "x-custom-key"), "header-token");
    assert!(header(&captured[2], "authorization").is_empty());
    assert_eq!(
        query_value(&captured[3], "key").as_deref(),
        Some("query-token")
    );
    assert!(header(&captured[3], "authorization").is_empty());
}

#[tokio::test]
async fn static_headers_are_applied_before_auth() {
    let (base_url, captured) = json_server("/chat/completions", chat_ok()).await;

    let mut cfg = config("static", HttpDialectKind::OpenAiChat, &base_url, "m");
    cfg.auth = auth(AuthMode::Bearer, "real-token", "");
    cfg.headers = vec![
        ("x-static".to_string(), "static-value".to_string()),
        ("authorization".to_string(), "Bearer static".to_string()),
    ];
    HttpEndpointProvider::new(cfg)
        .generate_content(&[Content::text("x")], GenerationConfig::default())
        .await
        .unwrap();

    let mut cfg = config("static", HttpDialectKind::OpenAiChat, &base_url, "m");
    cfg.auth = auth(AuthMode::Header, "real-key", "x-api-key");
    cfg.headers = vec![("x-api-key".to_string(), "static-key".to_string())];
    HttpEndpointProvider::new(cfg)
        .generate_content(&[Content::text("x")], GenerationConfig::default())
        .await
        .unwrap();

    let captured = captured.lock().unwrap();
    assert_eq!(header(&captured[0], "x-static"), "static-value");
    assert_eq!(header(&captured[0], "authorization"), "Bearer real-token");
    assert_eq!(header(&captured[1], "x-api-key"), "real-key");
}

#[test]
fn debug_redacts_tokens_and_sensitive_headers() {
    let mut cfg = config("debug", HttpDialectKind::OpenAiChat, "http://x", "m");
    cfg.auth = auth(AuthMode::Bearer, "super-secret-token", "");
    cfg.headers = vec![
        ("authorization".to_string(), "Bearer static".to_string()),
        ("x-static".to_string(), "visible".to_string()),
    ];
    let debug = format!("{cfg:?}");
    assert!(!debug.contains("super-secret-token"));
    assert!(!debug.contains("Bearer static"));
    assert!(debug.contains("visible"));
    assert!(!format!("{:?}", cfg.auth).contains("super-secret-token"));
}

// ---------- retry and errors ----------

#[tokio::test]
async fn retries_retryable_statuses_with_250_750_backoff() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let state = attempts.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move |req: Request| {
            let state = state.clone();
            async move {
                let _ = axum::body::to_bytes(req.into_body(), 1 << 20).await;
                let attempt = state.fetch_add(1, Ordering::SeqCst);
                if attempt < 2 {
                    error_response(StatusCode::INTERNAL_SERVER_ERROR, "boom")
                } else {
                    ok_json(chat_ok())
                }
            }
        }),
    );
    let base_url = serve(app).await;
    let mut cfg = config("retry", HttpDialectKind::OpenAiChat, &base_url, "m");
    cfg.auth = auth(AuthMode::Bearer, "token", "");
    let provider = HttpEndpointProvider::new(cfg);
    let started = std::time::Instant::now();
    let candidate = provider
        .generate_content(&[Content::text("x")], GenerationConfig::default())
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(candidate.content.parts[0].text, "ok");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert!(
        elapsed >= Duration::from_millis(900),
        "expected 250ms + 750ms backoff, took {elapsed:?}"
    );
}

#[tokio::test]
async fn retry_after_overrides_backoff() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let state = attempts.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move |req: Request| {
            let state = state.clone();
            async move {
                let _ = axum::body::to_bytes(req.into_body(), 1 << 20).await;
                let attempt = state.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    Response::builder()
                        .status(StatusCode::TOO_MANY_REQUESTS)
                        .header("retry-after", "0")
                        .body("slow down".to_string())
                        .unwrap()
                        .into_response()
                } else {
                    ok_json(chat_ok())
                }
            }
        }),
    );
    let base_url = serve(app).await;
    let mut cfg = config("retry", HttpDialectKind::OpenAiChat, &base_url, "m");
    cfg.auth = auth(AuthMode::Bearer, "token", "");
    let provider = HttpEndpointProvider::new(cfg)
        .with_retry_backoff([Duration::from_secs(5), Duration::from_secs(5)]);
    let started = std::time::Instant::now();
    provider
        .generate_content(&[Content::text("x")], GenerationConfig::default())
        .await
        .unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "Retry-After: 0 must override the 5s backoff"
    );
}

#[tokio::test]
async fn non_retryable_4xx_fails_after_one_attempt() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let state = attempts.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move |req: Request| {
            let state = state.clone();
            async move {
                let _ = axum::body::to_bytes(req.into_body(), 1 << 20).await;
                state.fetch_add(1, Ordering::SeqCst);
                error_response(StatusCode::BAD_REQUEST, "bad request")
            }
        }),
    );
    let base_url = serve(app).await;
    let mut cfg = config("retry", HttpDialectKind::OpenAiChat, &base_url, "m");
    cfg.auth = auth(AuthMode::Bearer, "token", "");
    let error = HttpEndpointProvider::new(cfg)
        .generate_content(&[Content::text("x")], GenerationConfig::default())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(error, "retry status 400: bad request");
}

#[test]
fn retry_after_parser_handles_seconds_http_dates_and_cap() {
    let now = DateTime::parse_from_rfc2822("Sun, 06 Nov 1994 08:49:37 GMT")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(parse_retry_after_value("0", now), Some(Duration::ZERO));
    assert_eq!(
        parse_retry_after_value("2", now),
        Some(Duration::from_secs(2))
    );
    assert_eq!(
        parse_retry_after_value("120", now),
        Some(Duration::from_secs(30))
    );
    assert_eq!(
        parse_retry_after_value("Sun, 06 Nov 1994 08:49:37 GMT", now),
        Some(Duration::ZERO)
    );
    let future = now + chrono::Duration::seconds(10);
    assert_eq!(
        parse_retry_after_value(&future.to_rfc2822(), now),
        Some(Duration::from_secs(10))
    );
    let far = now + chrono::Duration::seconds(120);
    assert_eq!(
        parse_retry_after_value(&far.to_rfc2822(), now),
        Some(Duration::from_secs(30))
    );
    assert_eq!(parse_retry_after_value("not-a-date", now), None);
    assert_eq!(parse_retry_after_value("", now), None);
}

#[tokio::test]
async fn error_body_is_truncated_and_never_contains_the_token() {
    let secret = "sk-super-secret-token-123";
    let body = format!("bad token {secret} {}", "x".repeat(3000));
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let body = body.clone();
            async move { error_response(StatusCode::UNAUTHORIZED, body) }
        }),
    );
    let base_url = serve(app).await;
    let mut cfg = config("openai_compat", HttpDialectKind::OpenAiChat, &base_url, "m");
    cfg.auth = auth(AuthMode::Bearer, secret, "");
    let error = HttpEndpointProvider::new(cfg)
        .generate_content(&[Content::text("x")], GenerationConfig::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("openai_compat status 401"), "{error}");
    assert!(!error.contains(secret), "{error}");
    assert!(error.contains("***"), "{error}");
    assert!(error.contains('…'), "{error}");
    assert!(
        error.len() < 2200,
        "error not truncated: {} bytes",
        error.len()
    );
}

// ---------- Anthropic ----------

#[tokio::test]
async fn anthropic_messages_headers_system_folding_and_usage() {
    let (base_url, captured) = json_server(
        "/v1/messages",
        json!({
            "content": [
                {"type": "text", "text": "hello "},
                {"type": "tool_use", "text": "skip"},
                {"type": "text", "text": "world"}
            ],
            "stop_reason": "max_tokens",
            "usage": {"input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 6}
        }),
    )
    .await;
    let mut cfg = config(
        "claude",
        HttpDialectKind::AnthropicMessages,
        &base_url,
        "claude-sonnet-4",
    );
    cfg.auth = auth(AuthMode::Header, "sk-ant-secret", "x-api-key");
    let provider = HttpEndpointProvider::new(cfg);
    let candidate = provider
        .generate_content(
            &[
                Content {
                    role: "system".into(),
                    parts: vec![Part {
                        text: "be nice".into(),
                    }],
                },
                Content {
                    role: "model".into(),
                    parts: vec![Part { text: "hi".into() }],
                },
                Content {
                    role: String::new(),
                    parts: vec![Part { text: "q".into() }],
                },
            ],
            GenerationConfig::default(),
        )
        .await
        .unwrap();
    assert_eq!(candidate.content.parts[0].text, "hello world");
    assert_eq!(candidate.finish_reason, "MAX_TOKENS");
    let usage = candidate.usage_metadata.unwrap();
    assert_eq!(usage.prompt_token_count, 10);
    assert_eq!(usage.candidates_token_count, 4);
    assert_eq!(usage.total_token_count, 14);
    assert_eq!(usage.cached_content_token_count, Some(6));

    let captured = captured.lock().unwrap();
    let request = &captured[0];
    assert_eq!(request.path, "/v1/messages");
    assert_eq!(header(request, "x-api-key"), "sk-ant-secret");
    assert_eq!(header(request, "anthropic-version"), "2023-06-01");
    assert_eq!(header(request, "content-type"), "application/json");
    assert_eq!(request.body["model"], "claude-sonnet-4");
    assert_eq!(request.body["max_tokens"], 4096);
    assert_eq!(request.body["system"], "be nice");
    assert!(request.body.get("temperature").is_none());
    assert_eq!(request.body["messages"][0]["role"], "assistant");
    assert_eq!(request.body["messages"][1]["role"], "user");
    assert_eq!(request.body["messages"][0]["content"][0]["type"], "text");
    assert_eq!(request.body["messages"][0]["content"][0]["text"], "hi");
}

#[tokio::test]
async fn anthropic_base_url_with_v1_is_not_duplicated() {
    let (base_url, captured) = json_server("/v1/messages", json!({"content": []})).await;
    let mut cfg = config(
        "claude",
        HttpDialectKind::AnthropicMessages,
        &format!("{base_url}/v1"),
        "m",
    );
    cfg.auth = auth(AuthMode::Header, "key", "x-api-key");
    HttpEndpointProvider::new(cfg)
        .generate_content(&[], GenerationConfig::default())
        .await
        .unwrap();
    assert_eq!(captured.lock().unwrap()[0].path, "/v1/messages");
}

#[tokio::test]
async fn claude_wrapper_new_with_base_url_targets_v1_messages() {
    let (base_url, captured) = json_server(
        "/v1/messages",
        json!({"content": [{"type": "text", "text": "ok"}]}),
    )
    .await;
    let provider = crate::ClaudeProvider::new_with_base_url(&base_url, "sk-ant", "claude-sonnet-4");
    let candidate = provider
        .generate_content(&[Content::text("hi")], GenerationConfig::default())
        .await
        .unwrap();
    assert_eq!(candidate.content.parts[0].text, "ok");
    let captured = captured.lock().unwrap();
    assert_eq!(captured[0].path, "/v1/messages");
    assert_eq!(header(&captured[0], "x-api-key"), "sk-ant");
}

#[tokio::test]
async fn claude_wrapper_defaults_empty_base_url() {
    let provider = crate::ClaudeProvider::new_with_base_url("", "key", "m");
    assert!(provider.is_functional().await);
}

#[tokio::test]
async fn claude_wrapper_does_not_retry() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let state = attempts.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move || {
            let state = state.clone();
            async move {
                state.fetch_add(1, Ordering::SeqCst);
                error_response(StatusCode::INTERNAL_SERVER_ERROR, "boom")
            }
        }),
    );
    let base_url = serve(app).await;
    let provider = crate::ClaudeProvider::new_with_base_url(&base_url, "k", "m");
    let error = provider
        .generate_content(&[], GenerationConfig::default())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(error, "claude status 500: boom");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

// ---------- Gemini ----------

#[tokio::test]
async fn gemini_generate_content_and_usage() {
    let (base_url, captured) = json_server(
        "/v1beta/models/gemini-2.5-flash:generateContent",
        json!({
            "candidates": [{
                "content": {"role": "model", "parts": [{"text": "Hello world"}]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 3,
                "candidatesTokenCount": 2,
                "totalTokenCount": 5
            }
        }),
    )
    .await;
    let mut cfg = config(
        "gemini",
        HttpDialectKind::Gemini,
        &base_url,
        "gemini-2.5-flash",
    );
    cfg.auth = auth(AuthMode::Query, "gemini-key", "");
    let provider = HttpEndpointProvider::new(cfg);
    let candidate = provider
        .generate_content(
            &[
                Content {
                    role: "system".into(),
                    parts: vec![Part { text: "sys".into() }],
                },
                Content::text("Hi"),
            ],
            GenerationConfig {
                temperature: 0.2,
                max_output_tokens: 64,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(candidate.content.parts[0].text, "Hello world");
    assert_eq!(candidate.finish_reason, "STOP");
    let usage = candidate.usage_metadata.unwrap();
    assert_eq!(usage.prompt_token_count, 3);
    assert_eq!(usage.total_token_count, 5);

    let captured = captured.lock().unwrap();
    let request = &captured[0];
    assert_eq!(
        request.path,
        "/v1beta/models/gemini-2.5-flash:generateContent"
    );
    assert_eq!(query_value(request, "key").as_deref(), Some("gemini-key"));
    assert_eq!(request.body["contents"][0]["role"], "user");
    assert_eq!(request.body["contents"][0]["parts"][0]["text"], "Hi");
    assert_eq!(request.body["systemInstruction"]["parts"][0]["text"], "sys");
    assert_eq!(request.body["generationConfig"]["temperature"], 0.2);
    assert_eq!(request.body["generationConfig"]["maxOutputTokens"], 64);
    assert!(request.body.get("routeHint").is_none());
}

#[tokio::test]
async fn gemini_embed_content_sends_output_dimensionality() {
    let (base_url, captured) = json_server(
        "/v1beta/models/text-embedding-004:embedContent",
        json!({"embedding": {"values": [0.1, 0.2]}}),
    )
    .await;
    let mut cfg = config(
        "gemini-embed",
        HttpDialectKind::Gemini,
        &format!("{base_url}/v1beta"),
        "text-embedding-004",
    );
    cfg.auth = auth(AuthMode::Query, "gemini-key", "");
    let provider = HttpEndpointProvider::new(cfg).with_dimensions(Some(2));
    let vector = provider.embed_text("hello").await.unwrap();
    assert_eq!(vector, vec![0.1, 0.2]);

    let captured = captured.lock().unwrap();
    let request = &captured[0];
    assert_eq!(
        request.path,
        "/v1beta/models/text-embedding-004:embedContent"
    );
    assert_eq!(request.body["model"], "models/text-embedding-004");
    assert_eq!(request.body["content"]["parts"][0]["text"], "hello");
    assert_eq!(request.body["outputDimensionality"], 2);
    assert_eq!(query_value(request, "key").as_deref(), Some("gemini-key"));
}

#[tokio::test]
async fn gemini_batch_embed_uses_batch_endpoint_and_preserves_order() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let state = captured.clone();
    let app = Router::new().route(
        "/v1beta/models/embed-model:batchEmbedContents",
        post(move |req: Request| {
            let state = state.clone();
            async move {
                let (path, query, headers, body) = capture(req).await;
                let count = body["requests"].as_array().unwrap().len();
                let embeddings: Vec<Value> = (0..count)
                    .map(|index| json!({"values": [index as f64, 1.0]}))
                    .collect();
                state.lock().unwrap().push(Captured {
                    path,
                    query,
                    headers,
                    body,
                });
                ok_json(json!({"embeddings": embeddings}))
            }
        }),
    );
    let base_url = serve(app).await;
    let provider = HttpEndpointProvider::new(config(
        "gemini-embed",
        HttpDialectKind::Gemini,
        &base_url,
        "embed-model",
    ));
    let vectors = provider
        .batch_embed_text(&["a".to_string(), "b".to_string()])
        .await
        .unwrap();
    assert_eq!(vectors, vec![vec![0.0, 1.0], vec![1.0, 1.0]]);

    let captured = captured.lock().unwrap();
    let request = &captured[0];
    assert_eq!(
        request.path,
        "/v1beta/models/embed-model:batchEmbedContents"
    );
    assert_eq!(request.body["requests"].as_array().unwrap().len(), 2);
    assert_eq!(request.body["requests"][0]["model"], "models/embed-model");
}

// ---------- Ollama ----------

#[tokio::test]
async fn ollama_chat_wire_contract_and_usage() {
    let (base_url, captured) = json_server(
        "/api/chat",
        json!({
            "message": {"role": "assistant", "content": "answer"},
            "prompt_eval_count": 7,
            "eval_count": 3
        }),
    )
    .await;
    let provider = HttpEndpointProvider::new(config(
        "local",
        HttpDialectKind::Ollama,
        &base_url,
        "qwen2.5-coder:7b",
    ));
    let candidate = provider
        .generate_content(
            &[
                Content {
                    role: String::new(),
                    parts: vec![Part { text: "q".into() }],
                },
                Content {
                    role: "model".into(),
                    parts: vec![Part {
                        text: "prev".into(),
                    }],
                },
            ],
            GenerationConfig {
                temperature: 0.3,
                max_output_tokens: 512,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(candidate.content.parts[0].text, "answer");
    let usage = candidate.usage_metadata.unwrap();
    assert_eq!(usage.prompt_token_count, 7);
    assert_eq!(usage.candidates_token_count, 3);
    assert_eq!(usage.total_token_count, 10);

    let captured = captured.lock().unwrap();
    let request = &captured[0];
    assert_eq!(request.path, "/api/chat");
    assert_eq!(request.body["model"], "qwen2.5-coder:7b");
    assert_eq!(request.body["stream"], false);
    assert_eq!(request.body["options"]["temperature"], 0.3);
    assert_eq!(request.body["options"]["num_predict"], 512);
    assert_eq!(request.body["messages"][0]["role"], "user");
    assert_eq!(request.body["messages"][1]["role"], "model");
}

#[tokio::test]
async fn ollama_embed_and_endpoint_probe() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let state = captured.clone();
    let app = Router::new().route(
        "/api/embed",
        post(move |req: Request| {
            let state = state.clone();
            async move {
                let (path, query, headers, body) = capture(req).await;
                let count = body["input"].as_array().map(Vec::len).unwrap_or(1);
                let embeddings: Vec<Vec<f64>> =
                    (0..count).map(|index| vec![index as f64, 1.0]).collect();
                state.lock().unwrap().push(Captured {
                    path,
                    query,
                    headers,
                    body,
                });
                ok_json(json!({"embeddings": embeddings, "prompt_eval_count": 5}))
            }
        }),
    );
    let base_url = serve(app).await;
    let provider = HttpEndpointProvider::new(config(
        "local-embed",
        HttpDialectKind::Ollama,
        &base_url,
        "nomic-embed-text",
    ))
    .with_dimensions(Some(2));
    let vectors = provider
        .batch_embed_text(&["a".to_string(), "b".to_string()])
        .await
        .unwrap();
    assert_eq!(vectors, vec![vec![0.0, 1.0], vec![1.0, 1.0]]);

    let probe = provider.test().await.unwrap();
    assert_eq!(probe.dimensions, Some(2));
    assert!(probe.detail.contains("dimensions=2"), "{}", probe.detail);
    assert!(probe.detail.contains("prompt_tokens=5"), "{}", probe.detail);

    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].path, "/api/embed");
    assert_eq!(captured[0].body["model"], "nomic-embed-text");
    assert_eq!(captured[0].body["input"], json!(["a", "b"]));
    assert_eq!(captured[1].body["input"], json!(["ping"]));
}

// ---------- capabilities, probing, extra body ----------

#[tokio::test]
async fn endpoint_test_probes_chat_for_chat_kinds() {
    let (base_url, captured) = json_server(
        "/chat/completions",
        json!({"choices": [{"message": {"role": "assistant", "content": "pong"}}]}),
    )
    .await;
    let mut cfg = config("probe", HttpDialectKind::OpenAiChat, &base_url, "m");
    cfg.auth = auth(AuthMode::Bearer, "token", "");
    let probe = HttpEndpointProvider::new(cfg).test().await.unwrap();
    assert_eq!(probe.dimensions, None);
    assert!(probe.detail.contains("chat probe ok"), "{}", probe.detail);
    assert!(probe.detail.contains("pong"), "{}", probe.detail);
    assert_eq!(captured.lock().unwrap()[0].body["max_tokens"], 8);
}

#[tokio::test]
async fn capability_mismatches_return_unsupported() {
    let embed = HttpEndpointProvider::new(config(
        "embed",
        HttpDialectKind::OpenAiEmbed,
        "http://127.0.0.1:9",
        "m",
    ));
    let error = embed
        .generate_content(&[], GenerationConfig::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "generate_content is not supported by provider 'embed'"
    );

    let chat = HttpEndpointProvider::new(config(
        "chat",
        HttpDialectKind::OpenAiChat,
        "http://127.0.0.1:9",
        "m",
    ));
    let error = chat.embed_text("x").await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "embed_text is not supported by provider 'chat'"
    );
    let error = chat.batch_embed_text(&["x".to_string()]).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "batch_embed_text is not supported by provider 'chat'"
    );
}

#[tokio::test]
async fn functional_requires_base_url_model_and_token_when_auth_is_enabled() {
    let mut cfg = config("functional", HttpDialectKind::OpenAiChat, "http://x", "m");
    cfg.auth = auth(AuthMode::Bearer, "", "");
    let provider = HttpEndpointProvider::new(cfg);
    assert!(!provider.is_functional().await);
    let error = provider.test().await.unwrap_err();
    assert_eq!(error.to_string(), "functional not configured");

    let mut cfg = config("functional", HttpDialectKind::OpenAiChat, "http://x", "m");
    cfg.auth = auth(AuthMode::None, "", "");
    assert!(HttpEndpointProvider::new(cfg).is_functional().await);

    let mut cfg = config("functional", HttpDialectKind::OpenAiChat, "", "m");
    cfg.auth = auth(AuthMode::None, "", "");
    assert!(!HttpEndpointProvider::new(cfg).is_functional().await);

    let mut cfg = config("functional", HttpDialectKind::OpenAiChat, "http://x", " ");
    cfg.auth = auth(AuthMode::None, "", "");
    assert!(!HttpEndpointProvider::new(cfg).is_functional().await);
}

#[tokio::test]
async fn extra_body_is_merged_at_top_level_without_replacing_core_fields() {
    let (base_url, captured) = json_server("/chat/completions", chat_ok()).await;
    let mut cfg = config(
        "extra",
        HttpDialectKind::OpenAiChat,
        &base_url,
        "core-model",
    );
    cfg.auth = auth(AuthMode::Bearer, "token", "");
    cfg.extra_body = json!({
        "reasoning_effort": "low",
        "model": "evil",
        "max_tokens": 999
    })
    .as_object()
    .unwrap()
    .clone();
    HttpEndpointProvider::new(cfg)
        .generate_content(
            &[Content::text("x")],
            GenerationConfig {
                max_output_tokens: 16,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let captured = captured.lock().unwrap();
    assert_eq!(captured[0].body["reasoning_effort"], "low");
    assert_eq!(captured[0].body["model"], "core-model");
    assert_eq!(captured[0].body["max_tokens"], 16);
}

#[tokio::test]
async fn openai_compat_wrapper_does_not_retry() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let state = attempts.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let state = state.clone();
            async move {
                state.fetch_add(1, Ordering::SeqCst);
                error_response(StatusCode::INTERNAL_SERVER_ERROR, "boom")
            }
        }),
    );
    let base_url = serve(app).await;
    let provider = crate::OpenAICompatProvider::new(&base_url, "sk", "m");
    let error = provider
        .generate_content(&[Content::text("x")], GenerationConfig::default())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(error, "openai_compat status 500: boom");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

/// WQ-8 R1: the endpoint provider carries the configured pricing hint; the
/// default keeps the blended path (`None`).
#[test]
fn cost_hint_builder_round_trips() {
    let cfg = config(
        "paid",
        HttpDialectKind::OpenAiChat,
        "https://api.example/v1",
        "m",
    );
    assert_eq!(HttpEndpointProvider::new(cfg.clone()).cost_hint(), None);
    let paid = HttpEndpointProvider::new(cfg.clone())
        .with_cost_hint(Some(CostHint::new(2.5, 10.0)))
        .cost_hint();
    assert_eq!(paid, Some(CostHint::new(2.5, 10.0)));
    // Free/subscription endpoints carry an explicit zero hint.
    let free = HttpEndpointProvider::new(cfg)
        .with_cost_hint(Some(CostHint::FREE))
        .cost_hint();
    assert_eq!(free, Some(CostHint::FREE));
    assert!(free.unwrap().is_free());
}
