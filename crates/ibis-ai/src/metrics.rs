//! WQ-14 T1.1 - L0 hot-path counters and the `MeteredProvider` decorator.
//!
//! Everything here is in-process and allocation-light: atomics for totals, one
//! short-lived mutex for the per-tool map and a fixed-bucket latency
//! histogram. There is no I/O and no database write; the `health` collector
//! flushes the counters on its cadence.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::error::AiError;
use crate::traits::{AIProvider, CostHint};
use crate::types::{Candidate, Content, GenerationConfig};

const LATENCY_BUCKETS: usize = 40;

#[derive(Debug, Clone)]
struct LatencyHistogram {
    buckets: [u64; LATENCY_BUCKETS],
    count: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; LATENCY_BUCKETS],
            count: 0,
        }
    }
}

impl LatencyHistogram {
    fn record(&mut self, elapsed: Duration) {
        let ms = elapsed.as_secs_f64() * 1_000.0;
        let index = if ms <= 1.0 {
            0
        } else {
            ((ms.log2().floor() as usize) + 1).min(LATENCY_BUCKETS - 1)
        };
        self.buckets[index] += 1;
        self.count += 1;
    }

    fn percentile(&self, p: f64) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let target = ((self.count as f64) * p).ceil() as u64;
        let mut seen = 0u64;
        for (index, count) in self.buckets.iter().enumerate() {
            seen += count;
            if seen >= target {
                return 2f64.powi(index as i32);
            }
        }
        2f64.powi((LATENCY_BUCKETS - 1) as i32)
    }

    fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}

#[derive(Debug, Default, Clone)]
struct ToolState {
    calls: u64,
    errors: u64,
    latency: LatencyHistogram,
}

/// One tool's counters in a [`MetricsSnapshot`].
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ToolCounter {
    pub calls: u64,
    pub errors: u64,
    pub latency_p50_ms: f64,
    pub latency_p95_ms: f64,
}

/// One AI provider/model's counters in a [`MetricsSnapshot`].
#[derive(Debug, Default, Clone, PartialEq)]
pub struct AiProviderCounter {
    pub calls: u64,
    pub errors: u64,
    pub tokens: u64,
    pub latency_p50_ms: f64,
    pub latency_p95_ms: f64,
}

/// Process-lifetime AI counters. Unlike [`MetricsSnapshot`] these are never
/// reset by the health collector's `flush`, so the topology panel shows totals
/// since process start.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct AiLifetime {
    pub calls: u64,
    pub errors: u64,
    pub tokens: u64,
    pub fallbacks: u64,
    pub latency_p50_ms: f64,
    pub latency_p95_ms: f64,
    pub providers: BTreeMap<String, AiProviderCounter>,
}

/// Point-in-time (or flushed) counters. Content-free by construction.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct MetricsSnapshot {
    pub tool_calls: u64,
    pub tool_errors: u64,
    pub tools: BTreeMap<String, ToolCounter>,
    pub ai_calls: u64,
    pub ai_errors: u64,
    pub ai_tokens: u64,
    pub ai_fallbacks: u64,
    pub ai_latency_p50_ms: f64,
    pub ai_latency_p95_ms: f64,
    /// Per `provider/model` AI counters (WQ-15 topology).
    pub ai_providers: BTreeMap<String, AiProviderCounter>,
    pub search_calls: u64,
    pub search_zero_results: u64,
    pub recall_hits: u64,
    pub expand_calls: u64,
}

#[derive(Debug, Default)]
struct ProviderState {
    calls: u64,
    errors: u64,
    tokens: u64,
    latency: LatencyHistogram,
}

/// Process-wide L0 counters. `Metrics::global()` is the instance wired into
/// `AppState`/the MCP dispatch; tests use `Metrics::default()`.
#[derive(Debug, Default)]
pub struct Metrics {
    tool_calls: AtomicU64,
    tool_errors: AtomicU64,
    tools: Mutex<BTreeMap<String, ToolState>>,
    ai_calls: AtomicU64,
    ai_errors: AtomicU64,
    ai_tokens: AtomicU64,
    ai_fallbacks: AtomicU64,
    ai_latency: Mutex<LatencyHistogram>,
    ai_providers: Mutex<BTreeMap<String, ProviderState>>,
    ai_calls_total: AtomicU64,
    ai_errors_total: AtomicU64,
    ai_tokens_total: AtomicU64,
    ai_fallbacks_total: AtomicU64,
    ai_latency_total: Mutex<LatencyHistogram>,
    ai_provider_totals: Mutex<BTreeMap<String, ProviderState>>,
    search_calls: AtomicU64,
    search_zero_results: AtomicU64,
    recall_hits: AtomicU64,
    expand_calls: AtomicU64,
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Process-wide instance used by the MCP dispatch, the search service and
    /// the `MeteredProvider`.
    pub fn global() -> &'static Arc<Metrics> {
        static GLOBAL: OnceLock<Arc<Metrics>> = OnceLock::new();
        GLOBAL.get_or_init(|| Arc::new(Metrics::new()))
    }

    pub fn record_tool(&self, name: &str, elapsed: Duration, is_error: bool) {
        self.tool_calls.fetch_add(1, Ordering::Relaxed);
        if is_error {
            self.tool_errors.fetch_add(1, Ordering::Relaxed);
        }
        let mut tools = self
            .tools
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let state = tools.entry(name.to_string()).or_default();
        state.calls += 1;
        if is_error {
            state.errors += 1;
        }
        state.latency.record(elapsed);
    }

    pub fn record_ai_call(&self, elapsed: Duration, tokens: u64, is_error: bool) {
        self.ai_calls.fetch_add(1, Ordering::Relaxed);
        self.ai_calls_total.fetch_add(1, Ordering::Relaxed);
        if is_error {
            self.ai_errors.fetch_add(1, Ordering::Relaxed);
            self.ai_errors_total.fetch_add(1, Ordering::Relaxed);
        }
        self.ai_tokens.fetch_add(tokens, Ordering::Relaxed);
        self.ai_tokens_total.fetch_add(tokens, Ordering::Relaxed);
        self.ai_latency
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .record(elapsed);
        self.ai_latency_total
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .record(elapsed);
    }

    /// Records one AI call against the aggregate counters and the
    /// `provider/model` row used by the live topology report.
    pub fn record_ai_call_for(
        &self,
        provider: &str,
        model: &str,
        elapsed: Duration,
        tokens: u64,
        is_error: bool,
    ) {
        self.record_ai_call(elapsed, tokens, is_error);
        let provider = provider.trim();
        let model = model.trim();
        if provider.is_empty() && model.is_empty() {
            return;
        }
        let key = if model.is_empty() {
            provider.to_string()
        } else if provider.is_empty() {
            model.to_string()
        } else {
            format!("{provider}/{model}")
        };
        let mut providers = self
            .ai_providers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let state = providers.entry(key.clone()).or_default();
        state.calls += 1;
        if is_error {
            state.errors += 1;
        }
        state.tokens += tokens;
        state.latency.record(elapsed);
        drop(providers);
        let mut totals = self
            .ai_provider_totals
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let state = totals.entry(key).or_default();
        state.calls += 1;
        if is_error {
            state.errors += 1;
        }
        state.tokens += tokens;
        state.latency.record(elapsed);
    }

    pub fn record_ai_fallback(&self) {
        self.ai_fallbacks.fetch_add(1, Ordering::Relaxed);
        self.ai_fallbacks_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_search(&self, hits: usize) {
        self.search_calls.fetch_add(1, Ordering::Relaxed);
        self.recall_hits.fetch_add(hits as u64, Ordering::Relaxed);
        if hits == 0 {
            self.search_zero_results.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_expand(&self) {
        self.expand_calls.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let tools = self
            .tools
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .map(|(name, state)| {
                (
                    name.clone(),
                    ToolCounter {
                        calls: state.calls,
                        errors: state.errors,
                        latency_p50_ms: state.latency.percentile(0.50),
                        latency_p95_ms: state.latency.percentile(0.95),
                    },
                )
            })
            .collect();
        let latency = self
            .ai_latency
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let ai_providers = self
            .ai_providers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .map(|(name, state)| {
                (
                    name.clone(),
                    AiProviderCounter {
                        calls: state.calls,
                        errors: state.errors,
                        tokens: state.tokens,
                        latency_p50_ms: state.latency.percentile(0.50),
                        latency_p95_ms: state.latency.percentile(0.95),
                    },
                )
            })
            .collect();
        MetricsSnapshot {
            tool_calls: self.tool_calls.load(Ordering::Relaxed),
            tool_errors: self.tool_errors.load(Ordering::Relaxed),
            tools,
            ai_calls: self.ai_calls.load(Ordering::Relaxed),
            ai_errors: self.ai_errors.load(Ordering::Relaxed),
            ai_tokens: self.ai_tokens.load(Ordering::Relaxed),
            ai_fallbacks: self.ai_fallbacks.load(Ordering::Relaxed),
            ai_latency_p50_ms: latency.percentile(0.50),
            ai_latency_p95_ms: latency.percentile(0.95),
            ai_providers,
            search_calls: self.search_calls.load(Ordering::Relaxed),
            search_zero_results: self.search_zero_results.load(Ordering::Relaxed),
            recall_hits: self.recall_hits.load(Ordering::Relaxed),
            expand_calls: self.expand_calls.load(Ordering::Relaxed),
        }
    }

    /// Process-lifetime AI counters, unaffected by [`Metrics::flush`].
    pub fn ai_lifetime(&self) -> AiLifetime {
        let latency = self
            .ai_latency_total
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let providers = self
            .ai_provider_totals
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .map(|(name, state)| {
                (
                    name.clone(),
                    AiProviderCounter {
                        calls: state.calls,
                        errors: state.errors,
                        tokens: state.tokens,
                        latency_p50_ms: state.latency.percentile(0.50),
                        latency_p95_ms: state.latency.percentile(0.95),
                    },
                )
            })
            .collect();
        AiLifetime {
            calls: self.ai_calls_total.load(Ordering::Relaxed),
            errors: self.ai_errors_total.load(Ordering::Relaxed),
            tokens: self.ai_tokens_total.load(Ordering::Relaxed),
            fallbacks: self.ai_fallbacks_total.load(Ordering::Relaxed),
            latency_p50_ms: latency.percentile(0.50),
            latency_p95_ms: latency.percentile(0.95),
            providers,
        }
    }

    /// Returns the deltas since the previous flush and resets the counters.
    /// The collector calls this once per light tick; no hot-path caller does.
    pub fn flush(&self) -> MetricsSnapshot {
        let tool_calls = self.tool_calls.swap(0, Ordering::Relaxed);
        let tool_errors = self.tool_errors.swap(0, Ordering::Relaxed);
        let tools = {
            let mut tools = self
                .tools
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            std::mem::take(&mut *tools)
        };
        let tools = tools
            .into_iter()
            .map(|(name, state)| {
                (
                    name,
                    ToolCounter {
                        calls: state.calls,
                        errors: state.errors,
                        latency_p50_ms: state.latency.percentile(0.50),
                        latency_p95_ms: state.latency.percentile(0.95),
                    },
                )
            })
            .collect();
        let latency = self
            .ai_latency
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        let ai_providers = {
            let mut providers = self
                .ai_providers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            std::mem::take(&mut *providers)
        }
        .into_iter()
        .map(|(name, state)| {
            (
                name,
                AiProviderCounter {
                    calls: state.calls,
                    errors: state.errors,
                    tokens: state.tokens,
                    latency_p50_ms: state.latency.percentile(0.50),
                    latency_p95_ms: state.latency.percentile(0.95),
                },
            )
        })
        .collect();
        MetricsSnapshot {
            tool_calls,
            tool_errors,
            tools,
            ai_calls: self.ai_calls.swap(0, Ordering::Relaxed),
            ai_errors: self.ai_errors.swap(0, Ordering::Relaxed),
            ai_tokens: self.ai_tokens.swap(0, Ordering::Relaxed),
            ai_fallbacks: self.ai_fallbacks.swap(0, Ordering::Relaxed),
            ai_latency_p50_ms: latency.percentile(0.50),
            ai_latency_p95_ms: latency.percentile(0.95),
            ai_providers,
            search_calls: self.search_calls.swap(0, Ordering::Relaxed),
            search_zero_results: self.search_zero_results.swap(0, Ordering::Relaxed),
            recall_hits: self.recall_hits.swap(0, Ordering::Relaxed),
            expand_calls: self.expand_calls.swap(0, Ordering::Relaxed),
        }
    }
}

/// `AIProvider` decorator that records calls/errors/tokens/latency in
/// [`Metrics`]. It forwards every method to the wrapped provider.
pub struct MeteredProvider {
    inner: Arc<dyn AIProvider>,
    metrics: Arc<Metrics>,
}

impl MeteredProvider {
    pub fn new(inner: Arc<dyn AIProvider>, metrics: Arc<Metrics>) -> Self {
        MeteredProvider { inner, metrics }
    }
}

#[async_trait]
impl AIProvider for MeteredProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn model(&self) -> Option<&str> {
        self.inner.model()
    }

    fn cache_identity(&self, route_hint: &str) -> String {
        self.inner.cache_identity(route_hint)
    }

    fn cost_hint(&self) -> Option<CostHint> {
        self.inner.cost_hint()
    }

    fn embedding_cost_hint(&self) -> Option<CostHint> {
        self.inner.embedding_cost_hint()
    }

    fn reasoning_cost_hint(&self) -> Option<CostHint> {
        self.inner.reasoning_cost_hint()
    }

    async fn is_functional(&self) -> bool {
        self.inner.is_functional().await
    }

    async fn embed_text(&self, text: &str) -> Result<Vec<f32>, AiError> {
        let started = Instant::now();
        let result = self.inner.embed_text(text).await;
        let (provider, model) = self
            .inner
            .embedding_identity()
            .unwrap_or((self.inner.name(), self.inner.model().unwrap_or("")));
        self.metrics
            .record_ai_call_for(provider, model, started.elapsed(), 0, result.is_err());
        result
    }

    async fn batch_embed_text(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, AiError> {
        let started = Instant::now();
        let result = self.inner.batch_embed_text(texts).await;
        let (provider, model) = self
            .inner
            .embedding_identity()
            .unwrap_or((self.inner.name(), self.inner.model().unwrap_or("")));
        self.metrics
            .record_ai_call_for(provider, model, started.elapsed(), 0, result.is_err());
        result
    }

    async fn generate_content(
        &self,
        contents: &[Content],
        config: GenerationConfig,
    ) -> Result<Candidate, AiError> {
        let started = Instant::now();
        let result = self.inner.generate_content(contents, config).await;
        let tokens = result
            .as_ref()
            .ok()
            .and_then(|candidate| candidate.usage_metadata.as_ref())
            .map(|usage| usage.total_token_count.max(0) as u64)
            .unwrap_or(0);
        let (provider, model) = self
            .inner
            .reasoning_identity()
            .unwrap_or((self.inner.name(), self.inner.model().unwrap_or("")));
        self.metrics.record_ai_call_for(
            provider,
            model,
            started.elapsed(),
            tokens,
            result.is_err(),
        );
        result
    }

    async fn stop(&self) {
        self.inner.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Content, Part, UsageMetadata};

    struct Fake {
        fail: bool,
    }

    #[async_trait]
    impl AIProvider for Fake {
        fn name(&self) -> &str {
            "fake"
        }

        fn embedding_identity(&self) -> Option<(&str, &str)> {
            Some(("fake-embed", "e1"))
        }

        fn reasoning_identity(&self) -> Option<(&str, &str)> {
            Some(("fake-reason", "r1"))
        }

        async fn is_functional(&self) -> bool {
            true
        }

        async fn embed_text(&self, _text: &str) -> Result<Vec<f32>, AiError> {
            Ok(vec![0.1, 0.2])
        }

        async fn generate_content(
            &self,
            _contents: &[Content],
            _config: GenerationConfig,
        ) -> Result<Candidate, AiError> {
            if self.fail {
                return Err(AiError::unsupported("fake", "generate_content"));
            }
            Ok(Candidate {
                content: Content {
                    role: "model".to_string(),
                    parts: vec![Part {
                        text: "ok".to_string(),
                    }],
                },
                finish_reason: "stop".to_string(),
                usage_metadata: Some(UsageMetadata {
                    prompt_token_count: 10,
                    candidates_token_count: 32,
                    total_token_count: 42,
                    cached_content_token_count: None,
                }),
            })
        }
    }

    #[test]
    fn counters_and_histograms_are_content_free() {
        let metrics = Metrics::new();
        metrics.record_tool("memory_search", Duration::from_millis(4), false);
        metrics.record_tool("memory_search", Duration::from_millis(8), true);
        metrics.record_ai_call(Duration::from_millis(20), 42, false);
        metrics.record_ai_fallback();
        metrics.record_search(0);
        metrics.record_search(3);
        metrics.record_expand();

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.tool_calls, 2);
        assert_eq!(snapshot.tool_errors, 1);
        assert_eq!(snapshot.tools["memory_search"].calls, 2);
        assert!(snapshot.tools["memory_search"].latency_p95_ms >= 8.0);
        assert_eq!(snapshot.ai_calls, 1);
        assert_eq!(snapshot.ai_tokens, 42);
        assert_eq!(snapshot.ai_fallbacks, 1);
        assert_eq!(snapshot.search_calls, 2);
        assert_eq!(snapshot.search_zero_results, 1);
        assert_eq!(snapshot.recall_hits, 3);
        assert_eq!(snapshot.expand_calls, 1);

        let flushed = metrics.flush();
        assert_eq!(flushed.tool_calls, 2);
        let after = metrics.snapshot();
        assert_eq!(after.tool_calls, 0);
        assert_eq!(after.ai_calls, 0);
        assert!(after.tools.is_empty());
    }

    #[test]
    fn per_provider_ai_counters_are_recorded() {
        let metrics = Metrics::new();
        metrics.record_ai_call_for("ollama", "qwen3.8-27b", Duration::from_millis(5), 10, false);
        metrics.record_ai_call_for("ollama", "qwen3.8-27b", Duration::from_millis(7), 0, true);
        let snapshot = metrics.snapshot();
        let row = &snapshot.ai_providers["ollama/qwen3.8-27b"];
        assert_eq!(row.calls, 2);
        assert_eq!(row.errors, 1);
        assert_eq!(row.tokens, 10);
        assert_eq!(snapshot.ai_calls, 2);
        assert_eq!(snapshot.ai_tokens, 10);
    }

    #[test]
    fn ai_lifetime_survives_flush() {
        let metrics = Metrics::new();
        metrics.record_ai_call_for("ollama", "qwen3.8-27b", Duration::from_millis(5), 10, false);
        metrics.record_ai_fallback();
        let flushed = metrics.flush();
        assert_eq!(flushed.ai_calls, 1);
        assert_eq!(metrics.snapshot().ai_calls, 0);

        let lifetime = metrics.ai_lifetime();
        assert_eq!(lifetime.calls, 1);
        assert_eq!(lifetime.tokens, 10);
        assert_eq!(lifetime.fallbacks, 1);
        assert_eq!(lifetime.providers["ollama/qwen3.8-27b"].calls, 1);
    }

    #[test]
    fn hot_path_record_stays_under_one_millisecond() {
        let metrics = Metrics::new();
        let start = Instant::now();
        for _ in 0..10_000 {
            metrics.record_tool("memory_search", Duration::from_micros(5), false);
        }
        let per_call = start.elapsed() / 10_000;
        assert!(
            per_call < Duration::from_millis(1),
            "record_tool average {per_call:?} exceeds the 1 ms hot-path budget"
        );
    }

    #[tokio::test]
    async fn metered_provider_records_success_error_and_tokens() {
        let metrics = Arc::new(Metrics::new());
        let provider = MeteredProvider::new(
            Arc::new(Fake { fail: false }) as Arc<dyn AIProvider>,
            metrics.clone(),
        );
        let candidate = provider
            .generate_content(&[], GenerationConfig::default())
            .await
            .expect("generate");
        assert_eq!(candidate.usage_metadata.unwrap().total_token_count, 42);
        assert!(provider.embed_text("x").await.is_ok());
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.ai_calls, 2);
        assert_eq!(snapshot.ai_errors, 0);
        assert_eq!(snapshot.ai_tokens, 42);
        assert_eq!(snapshot.ai_providers["fake-embed/e1"].calls, 1);
        assert_eq!(snapshot.ai_providers["fake-reason/r1"].calls, 1);
        let lifetime = metrics.ai_lifetime();
        assert_eq!(lifetime.providers["fake-embed/e1"].calls, 1);
        assert_eq!(lifetime.providers["fake-reason/r1"].tokens, 42);

        let failing = MeteredProvider::new(
            Arc::new(Fake { fail: true }) as Arc<dyn AIProvider>,
            metrics.clone(),
        );
        assert!(failing
            .generate_content(&[], GenerationConfig::default())
            .await
            .is_err());
        assert_eq!(metrics.snapshot().ai_errors, 1);
    }
}
