//! OpenAI-compatible chat reasoning provider: thin wrapper over the
//! `openai_chat` HTTP dialect.
//!
//! Keeps the historical constructor and wire/error behavior
//! (`POST {base}/chat/completions`, Bearer auth, `{provider} status ...`).

use async_trait::async_trait;

use crate::error::AiError;
use crate::http_endpoint::{
    AuthMode, HttpDialectKind, HttpEndpointAuth, HttpEndpointConfig, HttpEndpointProvider,
};
use crate::traits::{AIProvider, CostHint};
use crate::types::{Candidate, Content, GenerationConfig};

#[cfg(test)]
use crate::types::Part;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Implements `ReasoningProvider` for OpenAI-compatible chat APIs:
/// `POST {base}/chat/completions` with `Authorization: Bearer`.
pub struct OpenAICompatProvider {
    /// Kept for the existing constructor/test seam; the inner provider owns
    /// the normalized value.
    #[allow(dead_code)]
    base_url: String,
    inner: HttpEndpointProvider,
    /// WQ-8 R1: per-endpoint pricing; `None` keeps the blended rate.
    cost_hint: Option<CostHint>,
}

impl OpenAICompatProvider {
    /// Creates a provider; `base_url` should include `/v1` or the full prefix.
    pub fn new(base_url: &str, api_key: &str, model: &str) -> Self {
        let base_url = if base_url.is_empty() {
            DEFAULT_BASE_URL.to_string()
        } else {
            base_url.to_string()
        };
        let base_url = base_url.trim_end_matches('/').to_string();
        let inner = HttpEndpointProvider::new_with_retry(
            HttpEndpointConfig {
                name: "openai_compat".to_string(),
                kind: HttpDialectKind::OpenAiChat,
                base_url: base_url.clone(),
                auth: HttpEndpointAuth {
                    mode: AuthMode::Bearer,
                    token: api_key.to_string(),
                    name: String::new(),
                },
                headers: Vec::new(),
                model: model.to_string(),
                timeout: HTTP_TIMEOUT,
                extra_body: serde_json::Map::new(),
            },
            false,
        );
        OpenAICompatProvider {
            base_url,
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
}

#[async_trait]
impl AIProvider for OpenAICompatProvider {
    fn name(&self) -> &str {
        "openai_compat"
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
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use axum::Router;
    use std::sync::Arc;

    struct Captured {
        path: String,
        auth: String,
        content_type: String,
        body: serde_json::Value,
    }

    async fn capture_server() -> (String, Arc<std::sync::Mutex<Vec<Captured>>>) {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler_state = captured.clone();
        let app = Router::new().route(
            "/chat/completions",
            post(move |req: Request| {
                let captured = handler_state.clone();
                async move {
                    let auth = req
                        .headers()
                        .get("authorization")
                        .map(|v| v.to_str().unwrap().to_string())
                        .unwrap_or_default();
                    let content_type = req
                        .headers()
                        .get("content-type")
                        .map(|v| v.to_str().unwrap().to_string())
                        .unwrap_or_default();
                    let path = req.uri().path().to_string();
                    let body = axum::body::to_bytes(req.into_body(), 1 << 20)
                        .await
                        .unwrap()
                        .to_vec();
                    captured.lock().unwrap().push(Captured {
                        path,
                        auth,
                        content_type,
                        body: serde_json::from_slice(&body).unwrap(),
                    });
                    ok(r#"{"choices":[{"message":{"role":"assistant","content":"hi there"}}]}"#)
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
    async fn wire_contract_headers_and_role_mapping() {
        let (base_url, captured) = capture_server().await;
        let p = OpenAICompatProvider::new(&base_url, "sk-test", "gpt-x");
        assert!(p.is_functional().await);
        let cand = p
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

        assert_eq!(cand.content.role, "model");
        assert_eq!(cand.content.parts[0].text, "hi there");
        assert_eq!(cand.finish_reason, "STOP");

        let c = captured.lock().unwrap();
        assert_eq!(c[0].path, "/chat/completions");
        assert_eq!(c[0].auth, "Bearer sk-test");
        assert_eq!(c[0].content_type, "application/json");
        assert_eq!(c[0].body["model"], "gpt-x");
        assert_eq!(c[0].body["temperature"], 0.5);
        assert_eq!(c[0].body["max_tokens"], 256);
        assert_eq!(c[0].body["messages"][0]["role"], "assistant");
        assert_eq!(c[0].body["messages"][1]["role"], "user");
        assert_eq!(c[0].body["messages"][1]["content"], "qr");
        assert_eq!(c[0].body["messages"][2]["role"], "system");
    }

    #[tokio::test]
    async fn zero_fields_are_omitted() {
        let (base_url, captured) = capture_server().await;
        let p = OpenAICompatProvider::new(&base_url, "sk", "m");
        p.generate_content(&[Content::text("x")], GenerationConfig::default())
            .await
            .unwrap();
        let c = captured.lock().unwrap();
        assert!(c[0].body.get("temperature").is_none());
        assert!(c[0].body.get("max_tokens").is_none());
    }

    #[tokio::test]
    async fn error_status_carries_body() {
        let app = Router::new().route(
            "/chat/completions",
            post(|| async {
                Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body("boom".to_string())
                    .unwrap()
                    .into_response()
            }),
        );
        let base_url = serve(app).await;
        let p = OpenAICompatProvider::new(&base_url, "sk", "m");
        let err = p
            .generate_content(&[Content::text("x")], GenerationConfig::default())
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "openai_compat status 500: boom");
    }

    #[tokio::test]
    async fn unconfigured_provider_rejected() {
        let p = OpenAICompatProvider::new("", " ", "m");
        assert!(!p.is_functional().await);
        let err = p
            .generate_content(&[], GenerationConfig::default())
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "openai_compat not configured");
    }

    #[tokio::test]
    async fn default_base_url() {
        let p = OpenAICompatProvider::new("", "sk", "m");
        assert_eq!(p.base_url, "https://api.openai.com/v1");
        let p = OpenAICompatProvider::new("http://x/v1/", "sk", "m");
        assert_eq!(p.base_url, "http://x/v1");
    }

    /// WQ-8 R1: legacy construction keeps the blended path; the builder
    /// attaches a paid/free hint.
    #[test]
    fn cost_hint_builder_round_trips() {
        let legacy = OpenAICompatProvider::new("http://x/v1", "sk", "m");
        assert_eq!(legacy.cost_hint(), None);
        let paid = OpenAICompatProvider::new("http://x/v1", "sk", "m")
            .with_cost_hint(Some(CostHint::new(0.5, 1.5)));
        assert_eq!(paid.cost_hint(), Some(CostHint::new(0.5, 1.5)));
        let free = OpenAICompatProvider::new("http://x/v1", "sk", "m")
            .with_cost_hint(Some(CostHint::FREE));
        assert_eq!(free.cost_hint(), Some(CostHint::FREE));
    }
}
