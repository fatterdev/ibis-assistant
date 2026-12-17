//! HTTP endpoint provider and wire dialects.
//!
//! [`HttpEndpointProvider`] adapts one configured HTTP endpoint to the
//! [`AIProvider`] boundary. The wire format is selected by
//! [`HttpDialectKind`]: `openai_chat`, `openai_embed`, `anthropic_messages`,
//! `gemini` and `ollama`.
//!
//! The provider owns the generic HTTP behavior shared by every dialect:
//! authentication (`none`/`bearer`/`header`/`query`), static headers, timeouts,
//! retry/backoff on 429/500/502/503/504, and error redaction. Dialects only
//! build the URL/JSON body and parse the response.
//!
//! The existing concrete providers [`crate::OpenAICompatProvider`] and
//! [`crate::ClaudeProvider`] are thin wrappers over this module.
//! [`crate::GeminiProvider`] keeps its multi-key worker pool/pacing/usage
//! store and [`crate::OllamaProvider`]/[`crate::OllamaChatProvider`] keep
//! their local cache/queue behavior unchanged.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE, RETRY_AFTER};
use serde_json::{Map, Value};

use crate::error::AiError;
use crate::runner::http_client;
use crate::traits::{AIProvider, CostHint};
use crate::types::{Candidate, Content, GenerationConfig};

mod anthropic;
mod gemini;
mod ollama;
mod openai;

#[cfg(test)]
mod tests;

/// Request timeout used when [`HttpEndpointConfig::timeout`] is zero.
pub(crate) const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(120);

/// First try plus two retries.
const MAX_ATTEMPTS: usize = 3;

/// Backoff after the first and second failed attempt.
const RETRY_BACKOFF: [Duration; 2] = [Duration::from_millis(250), Duration::from_millis(750)];

/// `Retry-After` is capped so a broken endpoint cannot park a request forever.
const RETRY_AFTER_CAP: Duration = Duration::from_secs(30);

/// Error bodies are truncated before being embedded in an [`AiError`].
const ERROR_BODY_LIMIT: usize = 2048;

/// Batch size used by the embedding dialects.
pub(crate) const EMBED_BATCH_LIMIT: usize = 64;

/// Secrets shorter than this are not scrubbed from response bodies: a
/// one-character token would redact ordinary words.
const SECRET_REDACTION_MIN_LEN: usize = 4;

/// Wire dialect of an HTTP endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpDialectKind {
    OpenAiChat,
    OpenAiEmbed,
    AnthropicMessages,
    Gemini,
    Ollama,
}

impl HttpDialectKind {
    /// Stable configuration name (`openai_chat`, `openai_embed`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            HttpDialectKind::OpenAiChat => "openai_chat",
            HttpDialectKind::OpenAiEmbed => "openai_embed",
            HttpDialectKind::AnthropicMessages => "anthropic_messages",
            HttpDialectKind::Gemini => "gemini",
            HttpDialectKind::Ollama => "ollama",
        }
    }

    /// Parses a configuration `kind` value.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "openai_chat" => Some(HttpDialectKind::OpenAiChat),
            "openai_embed" => Some(HttpDialectKind::OpenAiEmbed),
            "anthropic_messages" => Some(HttpDialectKind::AnthropicMessages),
            "gemini" => Some(HttpDialectKind::Gemini),
            "ollama" => Some(HttpDialectKind::Ollama),
            _ => None,
        }
    }

    /// Default auth mode for the kind (configuration may override it).
    pub fn default_auth_mode(self) -> AuthMode {
        match self {
            HttpDialectKind::OpenAiChat | HttpDialectKind::OpenAiEmbed => AuthMode::Bearer,
            HttpDialectKind::AnthropicMessages => AuthMode::Header,
            HttpDialectKind::Gemini => AuthMode::Query,
            HttpDialectKind::Ollama => AuthMode::None,
        }
    }

    /// Whether the dialect implements `generate_content`.
    pub fn supports_chat(self) -> bool {
        matches!(
            self,
            HttpDialectKind::OpenAiChat
                | HttpDialectKind::AnthropicMessages
                | HttpDialectKind::Gemini
                | HttpDialectKind::Ollama
        )
    }

    /// Whether the dialect implements `embed_text`/`batch_embed_text`.
    pub fn supports_embed(self) -> bool {
        matches!(
            self,
            HttpDialectKind::OpenAiEmbed | HttpDialectKind::Gemini | HttpDialectKind::Ollama
        )
    }
}

/// How the endpoint authenticates a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    None,
    Bearer,
    Header,
    Query,
}

impl AuthMode {
    /// Stable configuration name (`none`, `bearer`, `header`, `query`).
    pub fn as_str(self) -> &'static str {
        match self {
            AuthMode::None => "none",
            AuthMode::Bearer => "bearer",
            AuthMode::Header => "header",
            AuthMode::Query => "query",
        }
    }

    /// Parses a configuration `auth` value.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Some(AuthMode::None),
            "bearer" => Some(AuthMode::Bearer),
            "header" => Some(AuthMode::Header),
            "query" => Some(AuthMode::Query),
            _ => None,
        }
    }
}

/// Resolved endpoint authentication.
#[derive(Clone)]
pub struct HttpEndpointAuth {
    pub mode: AuthMode,
    /// Resolved secret (file > environment). Empty for [`AuthMode::None`].
    pub token: String,
    /// Header/query name for [`AuthMode::Header`]/[`AuthMode::Query`]; ignored
    /// for bearer/none.
    pub name: String,
}

impl Default for HttpEndpointAuth {
    fn default() -> Self {
        HttpEndpointAuth {
            mode: AuthMode::None,
            token: String::new(),
            name: String::new(),
        }
    }
}

impl fmt::Debug for HttpEndpointAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token = if self.token.is_empty() { "" } else { "***" };
        f.debug_struct("HttpEndpointAuth")
            .field("mode", &self.mode)
            .field("token", &token)
            .field("name", &self.name)
            .finish()
    }
}

/// Runtime configuration of one HTTP endpoint.
#[derive(Clone)]
pub struct HttpEndpointConfig {
    /// Endpoint name, used for [`AIProvider::name`] and F17 spans.
    pub name: String,
    pub kind: HttpDialectKind,
    pub base_url: String,
    pub auth: HttpEndpointAuth,
    /// Static headers, applied before auth (auth wins on collision).
    pub headers: Vec<(String, String)>,
    pub model: String,
    pub timeout: Duration,
    /// Extra JSON body fields merged into the request (e.g. reasoning_effort).
    pub extra_body: Map<String, Value>,
}

impl HttpEndpointConfig {
    /// Builds a config with no auth, no static headers and the default
    /// 120-second timeout.
    pub fn new(
        name: impl Into<String>,
        kind: HttpDialectKind,
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        HttpEndpointConfig {
            name: name.into(),
            kind,
            base_url: base_url.into(),
            auth: HttpEndpointAuth::default(),
            headers: Vec::new(),
            model: model.into(),
            timeout: DEFAULT_HTTP_TIMEOUT,
            extra_body: Map::new(),
        }
    }
}

impl fmt::Debug for HttpEndpointConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, String)> = self
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), debug_header_value(name, value)))
            .collect();
        f.debug_struct("HttpEndpointConfig")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("auth", &self.auth)
            .field("headers", &headers)
            .field("model", &self.model)
            .field("timeout", &self.timeout)
            .field("extra_body", &self.extra_body)
            .finish()
    }
}

/// Result of a live capability probe ([`HttpEndpointProvider::test`]).
#[derive(Debug, Clone, Default)]
pub struct EndpointTest {
    pub latency_ms: u64,
    pub detail: String,
    pub dimensions: Option<usize>,
}

/// [`AIProvider`] over one configured HTTP endpoint.
pub struct HttpEndpointProvider {
    cfg: HttpEndpointConfig,
    http: reqwest::Client,
    retry_enabled: bool,
    retry_backoff: [Duration; 2],
    dimensions: Option<usize>,
    /// WQ-8 R1: per-endpoint pricing; `None` keeps the blended rate.
    cost_hint: Option<CostHint>,
}

impl HttpEndpointProvider {
    /// Builds a provider with the generic retry policy.
    pub fn new(cfg: HttpEndpointConfig) -> Self {
        Self::build(cfg, true)
    }

    /// Builds a provider without retries; used by the legacy wrappers to keep
    /// their exact pre-S1 behavior.
    pub(crate) fn new_with_retry(cfg: HttpEndpointConfig, retry_enabled: bool) -> Self {
        Self::build(cfg, retry_enabled)
    }

    fn build(mut cfg: HttpEndpointConfig, retry_enabled: bool) -> Self {
        cfg.base_url = cfg.base_url.trim().trim_end_matches('/').to_string();
        cfg.headers = resolve_headers(cfg.headers);
        let timeout = if cfg.timeout.is_zero() {
            DEFAULT_HTTP_TIMEOUT
        } else {
            cfg.timeout
        };
        HttpEndpointProvider {
            cfg,
            http: http_client(timeout),
            retry_enabled,
            retry_backoff: RETRY_BACKOFF,
            dimensions: None,
            cost_hint: None,
        }
    }

    pub fn name(&self) -> &str {
        &self.cfg.name
    }

    pub fn kind(&self) -> HttpDialectKind {
        self.cfg.kind
    }

    /// Configured model (always `Some` from [`AIProvider::model`]).
    pub fn model(&self) -> &str {
        &self.cfg.model
    }

    /// Normalized base URL (trailing slashes removed).
    pub fn base_url(&self) -> &str {
        &self.cfg.base_url
    }

    /// Authoritative embedding dimension, when the endpoint declares one.
    ///
    /// The frozen `HttpEndpointConfig` has no `dimensions` field, so the
    /// dimension is attached with this additive builder; it drives
    /// `outputDimensionality` (Gemini), `dimensions` (OpenAI embeddings) and
    /// response validation.
    pub fn with_dimensions(mut self, dimensions: Option<usize>) -> Self {
        self.dimensions = dimensions.filter(|dim| *dim > 0);
        self
    }

    pub fn dimensions(&self) -> Option<usize> {
        self.dimensions
    }

    /// WQ-8 R1: attaches the endpoint's pricing hint. `None` (the default)
    /// keeps the blended $0.15/1M rate; [`CostHint::FREE`] records $0 API
    /// cost for free/subscription endpoints.
    pub fn with_cost_hint(mut self, hint: Option<CostHint>) -> Self {
        self.cost_hint = hint;
        self
    }

    #[cfg(test)]
    fn with_retry_backoff(mut self, backoff: [Duration; 2]) -> Self {
        self.retry_backoff = backoff;
        self
    }

    /// Live capability probe used by settings diagnostics.
    ///
    /// Embed-only endpoints (`openai_embed`) and endpoints configured with an
    /// authoritative dimension probe embeddings; every other kind probes chat.
    pub async fn test(&self) -> Result<EndpointTest, AiError> {
        if !self.is_functional().await {
            return Err(AiError::NotConfigured {
                provider: self.name().to_string(),
            });
        }
        let started = std::time::Instant::now();
        let prefer_embed = self.cfg.kind == HttpDialectKind::OpenAiEmbed
            || (self.dimensions.is_some() && self.cfg.kind.supports_embed());
        if prefer_embed {
            let (vectors, usage) = self.embed(&["ping".to_string()], false).await?;
            let dimensions = vectors.first().map(Vec::len);
            let mut detail = format!("model={} embedding probe ok", self.model());
            if let Some(dim) = dimensions {
                detail.push_str(&format!(", dimensions={dim}"));
            }
            if let Some(usage) = usage.filter(|usage| !usage.is_zero()) {
                detail.push_str(&format!(
                    ", prompt_tokens={}, total_tokens={}",
                    usage.prompt_tokens, usage.total_tokens
                ));
            }
            Ok(EndpointTest {
                latency_ms: started.elapsed().as_millis() as u64,
                detail: redact_secret(&detail, &self.cfg.auth.token),
                dimensions,
            })
        } else {
            let candidate = self
                .generate_content(
                    &[Content::text("ping")],
                    GenerationConfig {
                        max_output_tokens: 8,
                        ..Default::default()
                    },
                )
                .await?;
            let text = truncate_chars(&candidate.content.joined_text(), 120);
            let detail = format!(
                "model={} chat probe ok, finish_reason={}, text={text}",
                self.model(),
                candidate.finish_reason
            );
            Ok(EndpointTest {
                latency_ms: started.elapsed().as_millis() as u64,
                detail: redact_secret(&detail, &self.cfg.auth.token),
                dimensions: None,
            })
        }
    }

    async fn embed(
        &self,
        texts: &[String],
        as_array: bool,
    ) -> Result<(Vec<Vec<f32>>, Option<EmbedUsage>), AiError> {
        let result = match self.cfg.kind {
            HttpDialectKind::OpenAiEmbed => openai::embed(self, texts, as_array).await,
            HttpDialectKind::Gemini => gemini::embed(self, texts, as_array).await,
            HttpDialectKind::Ollama => ollama::embed(self, texts).await,
            HttpDialectKind::OpenAiChat | HttpDialectKind::AnthropicMessages => {
                Err(AiError::unsupported(self.name(), "embed_text"))
            }
        }?;
        if let Some(usage) = result.1.filter(|usage| !usage.is_zero()) {
            tracing::debug!(
                endpoint = self.name(),
                prompt_tokens = usage.prompt_tokens,
                total_tokens = usage.total_tokens,
                "embedding usage"
            );
        }
        Ok(result)
    }

    /// Sends one JSON POST and returns the raw 2xx body.
    ///
    /// Header order is: default `content-type`, static headers, dialect
    /// headers, auth. Later insertions win, so auth always wins on a name
    /// collision. Retryable statuses are retried according to the provider
    /// policy; all other non-2xx statuses fail immediately.
    pub(crate) async fn post_json(
        &self,
        url: String,
        dialect_headers: &[(&str, &str)],
        body: Value,
    ) -> Result<Vec<u8>, AiError> {
        let body = serde_json::to_vec(&body).map_err(|error| {
            AiError::other(format!(
                "{}: failed to encode request body: {error}",
                self.name()
            ))
        })?;

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        for (name, value) in &self.cfg.headers {
            insert_header(&mut headers, name, value)?;
        }
        for (name, value) in dialect_headers {
            insert_header(&mut headers, name, value)?;
        }
        let mut query: Vec<(String, String)> = Vec::new();
        self.apply_auth(&mut headers, &mut query)?;

        let attempts = if self.retry_enabled { MAX_ATTEMPTS } else { 1 };
        for attempt in 0..attempts {
            let mut request = self
                .http
                .post(&url)
                .headers(headers.clone())
                .body(body.clone());
            if !query.is_empty() {
                request = request.query(&query);
            }
            let response = request.send().await.map_err(|error| {
                // `without_url` prevents a `?key=...` URL from leaking into
                // the transport error.
                AiError::Transport(format!("{}: {}", self.name(), error.without_url()))
            })?;
            let status = response.status().as_u16();
            let retry_after = parse_retry_after(response.headers(), Utc::now());
            let raw = response.bytes().await.map_err(|error| {
                AiError::Transport(format!("{}: {}", self.name(), error.without_url()))
            })?;
            if (200..300).contains(&status) {
                return Ok(raw.to_vec());
            }
            let error = self.status_error(status, &raw);
            if self.retry_enabled && is_retryable(status) && attempt + 1 < attempts {
                let delay = retry_after.unwrap_or_else(|| {
                    self.retry_backoff[attempt.min(self.retry_backoff.len() - 1)]
                });
                tracing::warn!(
                    endpoint = self.name(),
                    status,
                    attempt = attempt + 1,
                    ?delay,
                    "HTTP endpoint request failed; retrying"
                );
                tokio::time::sleep(delay).await;
                continue;
            }
            return Err(error);
        }
        Err(AiError::other(format!(
            "{}: request failed after {attempts} attempt(s)",
            self.name()
        )))
    }

    fn apply_auth(
        &self,
        headers: &mut HeaderMap,
        query: &mut Vec<(String, String)>,
    ) -> Result<(), AiError> {
        let auth = &self.cfg.auth;
        if auth.mode == AuthMode::None {
            return Ok(());
        }
        if auth.token.trim().is_empty() {
            return Err(AiError::NotConfigured {
                provider: self.name().to_string(),
            });
        }
        match auth.mode {
            AuthMode::None => {}
            AuthMode::Bearer => {
                insert_header(headers, "authorization", &format!("Bearer {}", auth.token))?;
            }
            AuthMode::Header => {
                let name = default_auth_name(&auth.name, "x-api-key");
                insert_header(headers, name, &auth.token)?;
            }
            AuthMode::Query => {
                let name = default_auth_name(&auth.name, "key");
                query.push((name.to_string(), auth.token.clone()));
            }
        }
        Ok(())
    }

    fn status_error(&self, status: u16, body: &[u8]) -> AiError {
        let body = truncate_body(body, ERROR_BODY_LIMIT);
        let body = redact_secret(&body, &self.cfg.auth.token);
        let body = body.trim();
        if body.is_empty() {
            AiError::other(format!("{} status {status}", self.name()))
        } else {
            AiError::other(format!("{} status {status}: {body}", self.name()))
        }
    }
}

#[async_trait]
impl AIProvider for HttpEndpointProvider {
    fn name(&self) -> &str {
        self.name()
    }

    fn model(&self) -> Option<&str> {
        Some(self.model())
    }

    fn cost_hint(&self) -> Option<CostHint> {
        self.cost_hint
    }

    async fn is_functional(&self) -> bool {
        !self.cfg.base_url.trim().is_empty()
            && !self.cfg.model.trim().is_empty()
            && (self.cfg.auth.mode == AuthMode::None || !self.cfg.auth.token.trim().is_empty())
    }

    async fn generate_content(
        &self,
        contents: &[Content],
        config: GenerationConfig,
    ) -> Result<Candidate, AiError> {
        if !self.cfg.kind.supports_chat() {
            return Err(AiError::unsupported(self.name(), "generate_content"));
        }
        if !self.is_functional().await {
            return Err(AiError::NotConfigured {
                provider: self.name().to_string(),
            });
        }
        match self.cfg.kind {
            HttpDialectKind::OpenAiChat => openai::chat(self, contents, config).await,
            HttpDialectKind::AnthropicMessages => anthropic::chat(self, contents, config).await,
            HttpDialectKind::Gemini => gemini::generate(self, contents, config).await,
            HttpDialectKind::Ollama => ollama::chat(self, contents, config).await,
            HttpDialectKind::OpenAiEmbed => unreachable!("embed-only kind guarded above"),
        }
    }

    async fn embed_text(&self, text: &str) -> Result<Vec<f32>, AiError> {
        if !self.cfg.kind.supports_embed() {
            return Err(AiError::unsupported(self.name(), "embed_text"));
        }
        if !self.is_functional().await {
            return Err(AiError::NotConfigured {
                provider: self.name().to_string(),
            });
        }
        let (mut vectors, _) = self.embed(&[text.to_string()], false).await?;
        vectors
            .pop()
            .ok_or_else(|| AiError::other(format!("{}: no embedding returned", self.name())))
    }

    async fn batch_embed_text(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, AiError> {
        if !self.cfg.kind.supports_embed() {
            return Err(AiError::unsupported(self.name(), "batch_embed_text"));
        }
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        if !self.is_functional().await {
            return Err(AiError::NotConfigured {
                provider: self.name().to_string(),
            });
        }
        let (vectors, _) = self.embed(texts, true).await?;
        Ok(vectors)
    }
}

/// Token accounting for embedding calls. `AIProvider` has no usage channel
/// for embeddings, so it is surfaced through [`EndpointTest::detail`] and
/// debug logs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct EmbedUsage {
    pub prompt_tokens: i64,
    pub total_tokens: i64,
}

impl EmbedUsage {
    fn add(&mut self, other: Self) {
        self.prompt_tokens += other.prompt_tokens;
        self.total_tokens += other.total_tokens;
    }

    fn is_zero(self) -> bool {
        self.prompt_tokens == 0 && self.total_tokens == 0
    }
}

/// Merges `extra_body` into a JSON object. Core dialect fields win: extra
/// fields only fill absent keys, so `model`/`input`/`messages` cannot be
/// silently replaced.
pub(crate) fn merge_extra_body(mut body: Value, extra: &Map<String, Value>) -> Value {
    if extra.is_empty() {
        return body;
    }
    if let Value::Object(map) = &mut body {
        for (key, value) in extra {
            map.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    body
}

/// Validates embedding count, non-zero length and consistent dimensions.
pub(crate) fn validate_embeddings(
    provider: &HttpEndpointProvider,
    vectors: Vec<Vec<f32>>,
    expected: usize,
) -> Result<Vec<Vec<f32>>, AiError> {
    if vectors.len() != expected {
        return Err(AiError::other(format!(
            "{}: expected {expected} embeddings, received {}",
            provider.name(),
            vectors.len()
        )));
    }
    let Some(dim) = vectors.first().map(Vec::len) else {
        return Ok(vectors);
    };
    if dim == 0 {
        return Err(AiError::other(format!(
            "{}: embedding response contained an empty vector",
            provider.name()
        )));
    }
    for (index, vector) in vectors.iter().enumerate() {
        if vector.len() != dim {
            return Err(AiError::other(format!(
                "{}: embedding dimension mismatch at index {index}: expected {dim}, received {}",
                provider.name(),
                vector.len()
            )));
        }
        if let Some(configured) = provider.dimensions {
            if vector.len() != configured {
                return Err(AiError::other(format!(
                    "{}: embedding dimension mismatch: configured {configured}, received {}",
                    provider.name(),
                    vector.len()
                )));
            }
        }
    }
    Ok(vectors)
}

fn default_auth_name<'a>(configured: &'a str, fallback: &'a str) -> &'a str {
    if configured.trim().is_empty() {
        fallback
    } else {
        configured.trim()
    }
}

/// Expands `${ENV_NAME}` references in static header values. A header whose
/// environment variable is missing is omitted with a warning (contract §2.2).
/// Values without placeholders are passed through, so an assembly that already
/// expanded them is unaffected.
fn resolve_headers(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers
        .into_iter()
        .filter_map(|(name, value)| match expand_env_placeholders(&value) {
            Ok(expanded) => Some((name, expanded)),
            Err(missing) => {
                tracing::warn!(
                    header = %name,
                    env = %missing,
                    "omitting static header: environment variable is not set"
                );
                None
            }
        })
        .collect()
}

fn expand_env_placeholders(value: &str) -> Result<String, String> {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            // Unclosed placeholder: keep the literal text.
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let name = &after[..end];
        if name.is_empty() {
            out.push_str("${}");
        } else {
            match std::env::var(name) {
                Ok(resolved) => out.push_str(&resolved),
                Err(_) => return Err(name.to_string()),
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn insert_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<(), AiError> {
    let name = HeaderName::from_bytes(name.trim().as_bytes())
        .map_err(|_| AiError::other(format!("invalid HTTP header name '{}'", name.trim())))?;
    let value = HeaderValue::from_str(value).map_err(|_| {
        // Never echo the value: it may be a credential.
        AiError::other(format!("invalid value for HTTP header '{}'", name.as_str()))
    })?;
    headers.insert(name, value);
    Ok(())
}

fn is_retryable(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504)
}

fn parse_retry_after(headers: &HeaderMap, now: DateTime<Utc>) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    parse_retry_after_value(value, now)
}

/// Parses `Retry-After` as integer seconds or an HTTP date, capped at
/// [`RETRY_AFTER_CAP`]. A date in the past yields zero.
fn parse_retry_after_value(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(seconds) = value.parse::<i64>() {
        return Some(Duration::from_secs(
            seconds.clamp(0, RETRY_AFTER_CAP.as_secs() as i64) as u64,
        ));
    }
    let target = DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|date| date.with_timezone(&Utc))
        .or_else(|| {
            NaiveDateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S GMT")
                .ok()
                .map(|date| date.and_utc())
        })?;
    let delta = target.signed_duration_since(now);
    if delta <= chrono::Duration::zero() {
        Some(Duration::ZERO)
    } else {
        Some(
            delta
                .to_std()
                .unwrap_or(Duration::ZERO)
                .min(RETRY_AFTER_CAP),
        )
    }
}

fn truncate_body(bytes: &[u8], limit: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= limit {
        return text.into_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

fn redact_secret(text: &str, secret: &str) -> String {
    let secret = secret.trim();
    if secret.len() < SECRET_REDACTION_MIN_LEN {
        return text.to_string();
    }
    text.replace(secret, "***")
}

fn is_sensitive_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "authorization"
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower.contains("token")
        || lower.contains("secret")
}

fn debug_header_value(name: &str, value: &str) -> String {
    if is_sensitive_header(name) {
        "***".to_string()
    } else {
        value.to_string()
    }
}
