//! ibis-ai — AI provider plumbing:
//! providers (openai-compat, claude, gemini pool, ollama embed/chat, IDE LM
//! bridge, MCP sampling), the generic HTTP endpoint dialect layer
//! (`openai_chat`, `openai_embed`, `anthropic_messages`, `gemini`, `ollama`),
//! the hybrid local/cloud router, the F0.5 ordered fallback chain, cloud
//! failover pool, cost tracker, batch embedding manager and the ollama
//! lifecycle runner.
//!
//! The fake-injection boundary for other lanes is [`AIProvider`]; [`Client`]
//! is the orchestrator consumers hold.

pub mod batch_manager;
pub mod claude;
pub mod client;
pub mod cloud_pool;
pub mod config;
pub mod cost;
pub mod cursor_lm;
pub mod decide;
pub mod embedding_cache;
pub mod error;
pub mod fallback;
pub mod gemini;
pub mod http_endpoint;
pub mod mcp_sampling;
pub mod metrics;
pub mod ollama;
pub mod ollama_chat;
pub mod openai_compat;
pub mod response_cache;
pub mod router;
pub mod runner;
pub mod telemetry;
pub mod traits;
pub mod types;

pub use batch_manager::{
    BatchManager, ChainedGitDirResolver, ChunkStore, CommitChunkWrite, CommitGitDirResolver,
    CommitPatchSource, CommitTxn, DiscoveryRootProbe, GitPatchSource, PendingChunkRow,
    PendingCommitRow, BATCH_SIZE, POLL_INTERVAL,
};
pub use claude::ClaudeProvider;
pub use client::Client;
pub use cloud_pool::{normalize_cloud_name, CloudPool};
pub use cost::{usage_cost, CostStore, CostTracker, BLENDED_USD_PER_MTOK};
pub use cursor_lm::{CursorLMProvider, DEFAULT_IDE_BRIDGE_URL};
pub use decide::{
    decide, decide_with_hint, DecideAnswer, DecideKind, DecideQuestion, DecideResult,
    DECIDE_INSTRUCTIONS, DECIDE_ROUTE_HINT, DECIDE_TEMPERATURE, DEFAULT_AUTO_THRESHOLD,
    DEFAULT_ESCALATE_THRESHOLD,
};
pub use embedding_cache::{embedding_cache_key, EmbeddingCacheStore};
pub use error::AiError;
pub use fallback::FallbackChain;
pub use gemini::{
    GeminiProvider, UsageStore, DEFAULT_GEMINI_BASE_URL, EMBEDDING_MODEL, GENERATION_MODEL,
    PREFERRED_GENERATION_MODEL,
};
pub use http_endpoint::{
    AuthMode, EndpointTest, HttpDialectKind, HttpEndpointAuth, HttpEndpointConfig,
    HttpEndpointProvider,
};
pub use mcp_sampling::{
    McpSamplingProvider, SamplingMessage, SamplingRequest, SamplingResponse, SamplingTransport,
    DEFAULT_SAMPLING_MAX_TOKENS,
};
pub use metrics::{MeteredProvider, Metrics, MetricsSnapshot, ToolCounter};
pub use ollama::OllamaProvider;
pub use ollama_chat::OllamaChatProvider;
pub use openai_compat::OpenAICompatProvider;
pub use response_cache::{
    response_cache_key, rules_fingerprint, CachedGenerate, CachedResponse, ResponseCacheStore,
};
pub use router::{LocalTier, ReasoningRouter, RouterConfig};
pub use runner::{
    ensure_ollama, ensure_ollama_binary, find_ollama_exec, start_ollama_daemon,
    EnsureOllamaOutcome, OllamaProcess,
};
pub use traits::{AIProvider, CostHint};
pub use types::{
    estimate_tokens, usage_id_for_key, BatchJobStatus, Candidate, Content, GenerationConfig,
    KeyConfig, Part, ResponseCacheCallSite, ResponseCacheSpec, UsageMetadata,
};

#[cfg(test)]
pub(crate) mod test_support {
    use axum::Router;

    pub async fn serve(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        format!("http://{addr}")
    }
}
