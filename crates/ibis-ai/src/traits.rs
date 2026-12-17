use async_trait::async_trait;

use crate::error::AiError;
use crate::types::{Candidate, Content, GenerationConfig};

/// WQ-8 R1: per-endpoint pricing hint (USD per million tokens).
///
/// `None` (the trait default) keeps the historical blended $0.15/1M
/// approximation in [`crate::CostTracker`]. `Some(CostHint::FREE)` records
/// **$0 API cost** for free/subscription endpoints (tokens are still counted);
/// `Some(CostHint { usd_per_mtok_in, usd_per_mtok_out })` bills the configured
/// input/output rates, with the D13 cached-token discount applied to the
/// prompt side exactly like the blended path.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CostHint {
    /// USD per 1M prompt (input) tokens.
    pub usd_per_mtok_in: f64,
    /// USD per 1M completion (output) tokens.
    pub usd_per_mtok_out: f64,
}

impl CostHint {
    /// Free or subscription-billed endpoint: tokens count, API cost is $0.
    pub const FREE: CostHint = CostHint {
        usd_per_mtok_in: 0.0,
        usd_per_mtok_out: 0.0,
    };

    pub const fn new(usd_per_mtok_in: f64, usd_per_mtok_out: f64) -> Self {
        CostHint {
            usd_per_mtok_in,
            usd_per_mtok_out,
        }
    }

    /// True when the endpoint bills nothing for API usage.
    pub fn is_free(&self) -> bool {
        self.usd_per_mtok_in == 0.0 && self.usd_per_mtok_out == 0.0
    }
}

/// The unified AI provider boundary — fake-injection seam for the search,
/// ingest, and server lanes ( split `EmbeddingProvider`/`ReasoningProvider`
/// into one trait; providers implement the half they support and the other
/// half's default methods return [`AiError::Unsupported`], mirroring how
/// code only ever called the half its interface exposed).
#[async_trait]
pub trait AIProvider: Send + Sync {
    fn name(&self) -> &str;

    /// Concrete model identifier when the provider wraps one (used by the
    /// D10 per-task routing log). Default `None`.
    fn model(&self) -> Option<&str> {
        None
    }

    /// WQ-15: the `(provider, model)` pair an embedding call actually hits.
    /// Composite adapters (the `Client` wrapper) override this so the live
    /// topology attributes calls to the real backend, not the adapter.
    fn embedding_identity(&self) -> Option<(&str, &str)> {
        None
    }

    /// WQ-15: the `(provider, model)` pair a reasoning call actually hits.
    fn reasoning_identity(&self) -> Option<(&str, &str)> {
        None
    }

    /// D12: stable identity of the model/routing configuration that serves
    /// `route_hint` — the model component of the response-cache key. The
    /// default is the concrete model when the provider exposes one, else the
    /// provider name; composite providers (router, fallback chain, cloud
    /// pool) override it to fingerprint their steps, so a model switch can
    /// never read a response cached under a different configuration.
    fn cache_identity(&self, route_hint: &str) -> String {
        let _ = route_hint;
        self.model()
            .map(str::to_string)
            .unwrap_or_else(|| self.name().to_string())
    }

    /// WQ-8 R1: explicit per-endpoint pricing for this provider.
    ///
    /// Default `None` preserves the historical blended $0.15/1M rate. A
    /// provider built from an endpoint with `cost = free|subscription` returns
    /// [`CostHint::FREE`]; a `paid` endpoint with configured prices returns
    /// those rates. Composite providers whose serving step varies per call
    /// (`FallbackChain`, `CloudPool`, `ReasoningRouter`) keep the default
    /// `None` and document it at the composite.
    fn cost_hint(&self) -> Option<CostHint> {
        None
    }

    /// Role-aware pricing for the embedding half of a provider.
    ///
    /// Providers that implement both halves keep one hint; the composite
    /// [`crate::Client`] adapter overrides this to return the hint of the
    /// embedding provider it actually calls. The default delegates to
    /// [`Self::cost_hint`].
    fn embedding_cost_hint(&self) -> Option<CostHint> {
        self.cost_hint()
    }

    /// Role-aware pricing for the reasoning half of a provider.
    ///
    /// The default delegates to [`Self::cost_hint`]; the [`crate::Client`]
    /// adapter overrides it to return the reasoning provider's hint.
    fn reasoning_cost_hint(&self) -> Option<CostHint> {
        self.cost_hint()
    }

    async fn is_functional(&self) -> bool;

    async fn embed_text(&self, text: &str) -> Result<Vec<f32>, AiError> {
        let _ = text;
        Err(AiError::unsupported(self.name(), "embed_text"))
    }

    async fn batch_embed_text(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, AiError> {
        let _ = texts;
        Err(AiError::unsupported(self.name(), "batch_embed_text"))
    }

    async fn generate_content(
        &self,
        contents: &[Content],
        config: GenerationConfig,
    ) -> Result<Candidate, AiError> {
        let _ = (contents, config);
        Err(AiError::unsupported(self.name(), "generate_content"))
    }

    /// Shuts down background resources (gemini worker pool, spawned daemons).
    /// Idempotent; default is a no-op.
    async fn stop(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Nothing;

    #[async_trait]
    impl AIProvider for Nothing {
        fn name(&self) -> &str {
            "nothing"
        }
        async fn is_functional(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn defaults_report_unsupported() {
        let p = Nothing;
        assert_eq!(
            p.embed_text("x").await.unwrap_err().to_string(),
            "embed_text is not supported by provider 'nothing'"
        );
        assert_eq!(
            p.generate_content(&[], GenerationConfig::default())
                .await
                .unwrap_err()
                .to_string(),
            "generate_content is not supported by provider 'nothing'"
        );
        p.stop().await;
    }

    /// WQ-8 R1: the default hint is `None` (blended path) for every role, so
    /// existing providers keep their exact pre-R1 billing behavior.
    #[test]
    fn default_cost_hint_is_none_for_every_role() {
        let p = Nothing;
        assert_eq!(p.cost_hint(), None);
        assert_eq!(p.embedding_cost_hint(), None);
        assert_eq!(p.reasoning_cost_hint(), None);
    }

    /// A provider with one hint serves it for both roles unless it overrides
    /// the role-aware accessors.
    #[test]
    fn role_hints_delegate_to_the_provider_hint() {
        struct Paid;
        #[async_trait]
        impl AIProvider for Paid {
            fn name(&self) -> &str {
                "paid"
            }
            fn cost_hint(&self) -> Option<CostHint> {
                Some(CostHint::new(2.0, 8.0))
            }
            async fn is_functional(&self) -> bool {
                true
            }
        }
        let p = Paid;
        assert_eq!(p.embedding_cost_hint(), Some(CostHint::new(2.0, 8.0)));
        assert_eq!(p.reasoning_cost_hint(), Some(CostHint::new(2.0, 8.0)));
    }

    #[test]
    fn free_hint_is_zero_for_both_sides() {
        assert!(CostHint::FREE.is_free());
        assert_eq!(CostHint::FREE.usd_per_mtok_in, 0.0);
        assert_eq!(CostHint::FREE.usd_per_mtok_out, 0.0);
        assert!(!CostHint::new(0.0, 1.0).is_free());
        assert!(!CostHint::new(1.0, 0.0).is_free());
    }
}
