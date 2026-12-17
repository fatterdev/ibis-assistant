//! Anthropic Claude reasoning provider: thin wrapper over the
//! `anthropic_messages` HTTP dialect (`x-api-key` + `anthropic-version`).

use async_trait::async_trait;

use crate::error::AiError;
use crate::http_endpoint::{
    AuthMode, HttpDialectKind, HttpEndpointAuth, HttpEndpointConfig, HttpEndpointProvider,
};
use crate::traits::{AIProvider, CostHint};
use crate::types::{Candidate, Content, GenerationConfig};

#[cfg(test)]
use crate::types::Part;

const DEFAULT_MODEL: &str = "claude-sonnet-4";
const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Anthropic Messages API reasoning provider.
pub struct ClaudeProvider {
    inner: HttpEndpointProvider,
    /// WQ-8 R1: per-endpoint pricing; `None` keeps the blended rate.
    cost_hint: Option<CostHint>,
}

impl ClaudeProvider {
    pub fn new(api_key: &str, model: &str) -> Self {
        Self::new_with_base_url(DEFAULT_BASE_URL, api_key, model)
    }

    /// Base URL override; the dialect appends `/v1/messages` unless the base
    /// already ends with `/v1` (or is the full endpoint). An empty base keeps
    /// the default `https://api.anthropic.com`.
    pub fn new_with_base_url(base_url: &str, api_key: &str, model: &str) -> Self {
        let model = if model.is_empty() {
            DEFAULT_MODEL.to_string()
        } else {
            model.to_string()
        };
        let base_url = if base_url.trim().is_empty() {
            DEFAULT_BASE_URL
        } else {
            base_url.trim()
        };
        let inner = HttpEndpointProvider::new_with_retry(
            HttpEndpointConfig {
                name: "claude".to_string(),
                kind: HttpDialectKind::AnthropicMessages,
                base_url: base_url.trim_end_matches('/').to_string(),
                auth: HttpEndpointAuth {
                    mode: AuthMode::Header,
                    token: api_key.to_string(),
                    name: "x-api-key".to_string(),
                },
                headers: Vec::new(),
                model,
                timeout: HTTP_TIMEOUT,
                extra_body: serde_json::Map::new(),
            },
            false,
        );
        ClaudeProvider {
            inner,
            cost_hint: None,
        }
    }

    /// WQ-8 R1: attaches the endpoint's pricing hint. `None` (the default)
    /// keeps the blended $0.15/1M rate; [`CostHint::FREE`] records $0 API
    /// cost for free/subscription endpoints.
    pub fn with_cost_hint(mut self, hint: Option<CostHint>) -> Self {
        self.cost_hint = hint;
        self
    }

    /// Full-endpoint override kept for the existing test seam / proxy
    /// deployments. A `.../v1/messages` endpoint is used verbatim; any other
    /// value is treated as a base URL.
    pub fn with_endpoint(api_key: &str, model: &str, endpoint: &str) -> Self {
        let endpoint = endpoint.trim_end_matches('/');
        let base_url = endpoint.strip_suffix("/v1/messages").unwrap_or(endpoint);
        Self::new_with_base_url(base_url, api_key, model)
    }
}

#[async_trait]
impl AIProvider for ClaudeProvider {
    fn name(&self) -> &str {
        "claude"
    }

    fn model(&self) -> Option<&str> {
        Some(self.inner.model())
    }

    fn cost_hint(&self) -> Option<CostHint> {
        self.cost_hint
    }

    async fn is_functional(&self) -> bool {
        self.inner.is_functional().await
    }

    async fn generate_content(
        &self,
        contents: &[Content],
        cfg: GenerationConfig,
    ) -> Result<Candidate, AiError> {
        self.inner.generate_content(contents, cfg).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::serve;
    use axum::extract::Request;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use axum::Router;
    use std::sync::Arc;

    struct Captured {
        headers: HeaderMap,
        body: serde_json::Value,
    }

    async fn capture_server() -> (String, Arc<std::sync::Mutex<Vec<Captured>>>) {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler_state = captured.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move |req: Request| {
                let captured = handler_state.clone();
                async move {
                    let headers = req.headers().clone();
                    let body = axum::body::to_bytes(req.into_body(), 1 << 20)
                        .await
                        .unwrap()
                        .to_vec();
                    captured.lock().unwrap().push(Captured {
                        headers,
                        body: serde_json::from_slice(&body).unwrap(),
                    });
                    ok(
                        r#"{"content":[{"type":"text","text":"hello "},{"type":"tool_use","text":"skip"},{"type":"text","text":"world"}]}"#,
                    )
                }
            }),
        );
        (serve(app).await, captured)
    }

    fn ok(body: &str) -> Response {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(body.to_string())
            .unwrap()
            .into_response()
    }

    #[tokio::test]
    async fn wire_contract_system_extraction_and_roles() {
        let (base_url, captured) = capture_server().await;
        let p = ClaudeProvider::with_endpoint("sk-ant", "", &format!("{base_url}/v1/messages"));
        assert!(p.is_functional().await);
        let cand = p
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

        assert_eq!(cand.content.parts[0].text, "hello world");
        assert_eq!(cand.content.role, "model");
        assert_eq!(cand.finish_reason, "STOP");

        let c = captured.lock().unwrap();
        assert_eq!(c[0].headers.get("x-api-key").unwrap(), "sk-ant");
        assert_eq!(c[0].headers.get("anthropic-version").unwrap(), "2023-06-01");
        assert_eq!(c[0].body["model"], "claude-sonnet-4");
        assert_eq!(c[0].body["max_tokens"], 4096);
        assert_eq!(c[0].body["system"], "be nice");
        assert_eq!(c[0].body["messages"][0]["role"], "assistant");
        assert_eq!(c[0].body["messages"][1]["role"], "user");
        assert!(c[0].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["role"] != "system"));
    }

    #[tokio::test]
    async fn max_tokens_override_and_default_model() {
        let (base_url, captured) = capture_server().await;
        let p =
            ClaudeProvider::with_endpoint("k", "claude-opus-9", &format!("{base_url}/v1/messages"));
        p.generate_content(
            &[],
            GenerationConfig {
                max_output_tokens: 128,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let c = captured.lock().unwrap();
        assert_eq!(c[0].body["max_tokens"], 128);
        assert_eq!(c[0].body["model"], "claude-opus-9");
    }

    #[tokio::test]
    async fn error_status_carries_body() {
        let app = Router::new().route(
            "/v1/messages",
            post(|| async {
                Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .body("bad key".to_string())
                    .unwrap()
                    .into_response()
            }),
        );
        let base_url = serve(app).await;
        let p = ClaudeProvider::with_endpoint("k", "", &format!("{base_url}/v1/messages"));
        let err = p
            .generate_content(&[], GenerationConfig::default())
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "claude status 401: bad key");
    }

    #[tokio::test]
    async fn unconfigured_provider_rejected() {
        let p = ClaudeProvider::new("  ", "");
        assert!(!p.is_functional().await);
        let err = p
            .generate_content(&[], GenerationConfig::default())
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "claude not configured");
    }

    /// WQ-8 R1: legacy construction keeps the blended path; the builder
    /// attaches a paid/free hint.
    #[test]
    fn cost_hint_builder_round_trips() {
        let legacy = ClaudeProvider::new("k", "");
        assert_eq!(legacy.cost_hint(), None);
        let paid = ClaudeProvider::new("k", "").with_cost_hint(Some(CostHint::new(3.0, 15.0)));
        assert_eq!(paid.cost_hint(), Some(CostHint::new(3.0, 15.0)));
        let free = ClaudeProvider::new("k", "").with_cost_hint(Some(CostHint::FREE));
        assert_eq!(free.cost_hint(), Some(CostHint::FREE));
    }
}
