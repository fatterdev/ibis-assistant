//! Cost tracker: increments `tokens_used` on the
//! related entity and logs a cost debug line.
//!
//! WQ-8 R1: pricing is per endpoint. [`CostTracker::record_usage`] keeps the
//! historical blended $0.15/1M approximation; the additive
//! [`CostTracker::record_usage_with_hint`] bills a provider's [`CostHint`]
//! instead (`free`/`subscription` = $0 API cost, `paid` = configured
//! USD/MTok). The token counter itself never depends on pricing.

use std::sync::Arc;

use async_trait::async_trait;

use crate::error::AiError;
use crate::traits::CostHint;
use crate::types::estimate_tokens;

/// Blended rate used when no per-endpoint hint is available
/// (input+output simplification, $0.15 per 1M billed tokens).
pub const BLENDED_USD_PER_MTOK: f64 = 0.15;

/// Persistence seam for token accounting. SQL
/// contract for the db-lane adapter:
/// `UPDATE <record_id> SET tokens_used = (tokens_used OR 0) + <total>;`
#[async_trait]
pub trait CostStore: Send + Sync {
    async fn increment_tokens(&self, record_id: &str, total: u64) -> Result<(), AiError>;
}

pub struct CostTracker {
    store: Option<Arc<dyn CostStore>>,
}

impl CostTracker {
    pub fn new(store: Option<Arc<dyn CostStore>>) -> Self {
        CostTracker { store }
    }

    /// Records one chat/reasoning turn with the blended rate.
    ///
    /// Kept for the existing call sites (and as the exact pre-R1 behavior):
    /// delegates to [`Self::record_usage_with_hint`] with `None`.
    pub async fn record_usage(
        &self,
        related_entity_id: &str,
        prompt_tokens: u64,
        candidates_tokens: u64,
        cached_tokens: u64,
    ) {
        self.record_usage_with_hint(
            related_entity_id,
            prompt_tokens,
            candidates_tokens,
            cached_tokens,
            None,
        )
        .await;
    }

    /// Records one chat/reasoning turn and logs its API cost.
    ///
    /// `cached_tokens` (D13) is the provider-reported count of prompt tokens
    /// served from its prompt cache: the billing approximation scales the
    /// recorded prompt side to `prompt − 0.9 × cached` (cache reads bill at
    /// ~10% of the full prompt price on every major provider), so
    /// `tokens_used` accumulates billed tokens.
    ///
    /// `hint` selects the pricing: `None` = the historical blended
    /// [`BLENDED_USD_PER_MTOK`] rate; `Some(CostHint::FREE)` = $0 API cost for
    /// free/subscription endpoints (tokens still count); `Some(paid)` = the
    /// configured USD per 1M input/output tokens, with the same D13 discount
    /// applied to the prompt side.
    pub async fn record_usage_with_hint(
        &self,
        related_entity_id: &str,
        prompt_tokens: u64,
        candidates_tokens: u64,
        cached_tokens: u64,
        hint: Option<&CostHint>,
    ) {
        // Saturating on purpose: a provider reporting more cached tokens than
        // prompt tokens must never inflate (or panic on) the billing.
        let discount = cached_tokens.saturating_mul(9) / 10;
        let billed_prompt = prompt_tokens.saturating_sub(discount);
        let total = billed_prompt + candidates_tokens;
        if total == 0 {
            return;
        }
        if let Some(store) = &self.store {
            if let Err(e) = store.increment_tokens(related_entity_id, total).await {
                tracing::error!("Failed to record token usage on {related_entity_id}: {e}");
            }
        }
        let cost = usage_cost(billed_prompt, candidates_tokens, hint);
        let pricing = match hint {
            None => "blended",
            Some(hint) if hint.is_free() => "free",
            Some(_) => "endpoint",
        };
        if cached_tokens > 0 {
            tracing::debug!(
                "Tokens used: {total} (cached {cached_tokens}, billed prompt {billed_prompt}/{prompt_tokens}, saved ~{discount}; Cost: ~${cost:.5}, {pricing}) for {related_entity_id}"
            );
        } else if cost > 0.0001 {
            tracing::debug!(
                "Tokens used: {total} (Cost: ~${cost:.5}, {pricing}) for {related_entity_id}"
            );
        }
    }

    /// Estimates tokens for an embedding request (same `len/3` heuristic as
    /// the rate limiter) and records it with the blended rate.
    pub async fn record_embedding_usage(&self, related_entity_id: &str, text: &str) {
        self.record_embedding_usage_with_hint(related_entity_id, text, None)
            .await;
    }

    /// Estimates tokens for an embedding request and records it with the
    /// provider's pricing hint. Embedding requests have no completion side, so
    /// only `usd_per_mtok_in` contributes to the cost.
    pub async fn record_embedding_usage_with_hint(
        &self,
        related_entity_id: &str,
        text: &str,
        hint: Option<&CostHint>,
    ) {
        self.record_usage_with_hint(related_entity_id, estimate_tokens(text) as u64, 0, 0, hint)
            .await;
    }
}

/// USD cost of one turn for the billed token counts.
///
/// `None` keeps the blended [`BLENDED_USD_PER_MTOK`] rate. An explicit hint
/// bills input and output separately; the caller passes the D13-discounted
/// prompt count as `billed_prompt`. Non-finite or negative rates are treated
/// as zero so a bad config can never poison the log line.
pub fn usage_cost(billed_prompt: u64, candidates: u64, hint: Option<&CostHint>) -> f64 {
    let blended =
        || (billed_prompt.saturating_add(candidates)) as f64 / 1_000_000.0 * BLENDED_USD_PER_MTOK;
    let Some(hint) = hint else {
        return blended();
    };
    let rate = |value: f64| {
        if value.is_finite() {
            value.max(0.0)
        } else {
            0.0
        }
    };
    (billed_prompt as f64 * rate(hint.usd_per_mtok_in)
        + candidates as f64 * rate(hint.usd_per_mtok_out))
        / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct FakeStore {
        calls: AtomicU64,
        last: std::sync::Mutex<(String, u64)>,
        fail: bool,
    }

    impl FakeStore {
        fn new(fail: bool) -> Self {
            FakeStore {
                calls: AtomicU64::new(0),
                last: std::sync::Mutex::new((String::new(), 0)),
                fail,
            }
        }
    }

    #[async_trait]
    impl CostStore for FakeStore {
        async fn increment_tokens(&self, record_id: &str, total: u64) -> Result<(), AiError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last.lock().unwrap() = (record_id.to_string(), total);
            if self.fail {
                Err(AiError::other("db down"))
            } else {
                Ok(())
            }
        }
    }

    fn approx(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-12,
            "expected {expected}, got {actual}"
        );
    }

    #[tokio::test]
    async fn records_total_tokens() {
        let store = Arc::new(FakeStore::new(false));
        let tracker = CostTracker::new(Some(store.clone() as Arc<dyn CostStore>));
        tracker
            .record_usage("system:search_agentic", 120, 80, 0)
            .await;
        assert_eq!(store.calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.last.lock().unwrap().0, "system:search_agentic");
        assert_eq!(store.last.lock().unwrap().1, 200);
    }

    /// D13: cached prompt tokens bill at ~10% — the recorded `tokens_used`
    /// total scales to `prompt − 0.9 × cached + candidates`.
    #[tokio::test]
    async fn cached_tokens_discount_billing() {
        let store = Arc::new(FakeStore::new(false));
        let tracker = CostTracker::new(Some(store.clone() as Arc<dyn CostStore>));
        // 100 prompt, 80 cached → discount 72 → billed prompt 28 → 28 + 50 = 78.
        tracker.record_usage("x", 100, 50, 80).await;
        assert_eq!(store.calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.last.lock().unwrap().1, 78);
    }

    /// A provider reporting more cached than prompt tokens must not inflate
    /// the bill: saturating subtraction floors the billed prompt at 0.
    #[tokio::test]
    async fn cached_tokens_never_exceed_prompt_billing() {
        let store = Arc::new(FakeStore::new(false));
        let tracker = CostTracker::new(Some(store.clone() as Arc<dyn CostStore>));
        tracker.record_usage("x", 10, 0, 100).await;
        // discount 90 > prompt 10 → billed prompt 0 → total 0 → skipped.
        assert_eq!(store.calls.load(Ordering::SeqCst), 0);
        tracker.record_usage("x", 10, 5, 100).await;
        assert_eq!(store.calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.last.lock().unwrap().1, 5);
    }

    #[tokio::test]
    async fn zero_total_is_skipped() {
        let store = Arc::new(FakeStore::new(false));
        let tracker = CostTracker::new(Some(store.clone() as Arc<dyn CostStore>));
        tracker.record_usage("x", 0, 0, 0).await;
        assert_eq!(store.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn store_failure_is_logged_not_raised() {
        let store = Arc::new(FakeStore::new(true));
        let tracker = CostTracker::new(Some(store.clone() as Arc<dyn CostStore>));
        tracker.record_usage("x", 5, 5, 0).await;
        assert_eq!(store.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn embedding_usage_uses_estimate() {
        let store = Arc::new(FakeStore::new(false));
        let tracker = CostTracker::new(Some(store.clone() as Arc<dyn CostStore>));
        tracker
            .record_embedding_usage("system:search_vector", "aaaaaa")
            .await; // 6/3+1 = 3
        assert_eq!(store.last.lock().unwrap().1, 3);
        tracker
            .record_embedding_usage("system:search_vector", "")
            .await;
        assert_eq!(store.calls.load(Ordering::SeqCst), 1); // estimate 0 → skipped
    }

    #[tokio::test]
    async fn nil_store_is_noop() {
        let tracker = CostTracker::new(None);
        tracker.record_usage("x", 10, 10, 0).await;
        tracker.record_embedding_usage("x", "text").await;
        tracker
            .record_usage_with_hint("x", 10, 10, 0, Some(&CostHint::FREE))
            .await;
    }

    // --- WQ-8 R1 pricing ---------------------------------------------------

    /// Default `None` preserves the blended $0.15/1M path exactly: input and
    /// output share one rate.
    #[test]
    fn default_hint_keeps_the_blended_rate() {
        approx(usage_cost(1_000_000, 0, None), 0.15);
        approx(usage_cost(0, 1_000_000, None), 0.15);
        approx(usage_cost(500_000, 500_000, None), 0.15);
        approx(usage_cost(120, 80, None), 200.0 / 1_000_000.0 * 0.15);
    }

    /// `CostTracker::record_usage` delegates with `None`: the recorded token
    /// totals are byte-identical to the pre-R1 path.
    #[tokio::test]
    async fn record_usage_delegates_with_no_hint() {
        let store = Arc::new(FakeStore::new(false));
        let tracker = CostTracker::new(Some(store.clone() as Arc<dyn CostStore>));
        tracker.record_usage("x", 100, 50, 80).await;
        assert_eq!(store.last.lock().unwrap().1, 78);
        // The delegated path bills the same blended rate as the pure helper.
        approx(usage_cost(28, 50, None), 78.0 / 1_000_000.0 * 0.15);
    }

    /// Free/subscription endpoints record $0 API cost; tokens are still
    /// counted (quota/observability must not depend on pricing).
    #[tokio::test]
    async fn free_hint_records_zero_cost_but_counts_tokens() {
        let store = Arc::new(FakeStore::new(false));
        let tracker = CostTracker::new(Some(store.clone() as Arc<dyn CostStore>));
        tracker
            .record_usage_with_hint(
                "system:search_agentic",
                1_000,
                500,
                0,
                Some(&CostHint::FREE),
            )
            .await;
        assert_eq!(store.calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.last.lock().unwrap().1, 1_500);
        approx(usage_cost(1_000, 500, Some(&CostHint::FREE)), 0.0);
        // Even a huge free-tier turn bills nothing.
        approx(
            usage_cost(10_000_000, 10_000_000, Some(&CostHint::FREE)),
            0.0,
        );
    }

    /// Paid endpoints bill the configured USD/MTok on each side separately.
    #[test]
    fn paid_hint_bills_input_and_output_rates() {
        let hint = CostHint::new(3.0, 15.0);
        approx(usage_cost(1_000_000, 0, Some(&hint)), 3.0);
        approx(usage_cost(0, 1_000_000, Some(&hint)), 15.0);
        approx(usage_cost(500_000, 250_000, Some(&hint)), 1.5 + 3.75);
        // The blended path would have charged both sides 0.15/1M.
        approx(usage_cost(500_000, 250_000, None), 0.1125);
    }

    /// D13 still applies with an explicit hint: cached prompt tokens bill at
    /// ~10% of the input rate.
    #[test]
    fn cached_discount_applies_to_paid_hint() {
        let hint = CostHint::new(3.0, 15.0);
        // 100 prompt, 80 cached → billed prompt 28 → 28*3/1e6 + 50*15/1e6.
        approx(
            usage_cost(28, 50, Some(&hint)),
            28.0 * 3.0 / 1_000_000.0 + 50.0 * 15.0 / 1_000_000.0,
        );
        // Without the discount it would be 100*3 + 50*15.
        assert!(usage_cost(28, 50, Some(&hint)) < usage_cost(100, 50, Some(&hint)));
    }

    /// An embedding turn has no completion side: only the input rate applies.
    #[tokio::test]
    async fn embedding_hint_uses_the_input_rate_only() {
        let store = Arc::new(FakeStore::new(false));
        let tracker = CostTracker::new(Some(store.clone() as Arc<dyn CostStore>));
        tracker
            .record_embedding_usage_with_hint(
                "system:search_vector",
                "aaaaaa",
                Some(&CostHint::new(0.02, 999.0)),
            )
            .await;
        assert_eq!(store.last.lock().unwrap().1, 3);
        approx(
            usage_cost(3, 0, Some(&CostHint::new(0.02, 999.0))),
            0.00000006,
        );
    }

    /// Invalid rates (negative/NaN/infinite) cannot produce a negative or NaN
    /// cost line.
    #[test]
    fn invalid_rates_are_treated_as_zero() {
        let hint = CostHint::new(f64::NAN, -4.0);
        approx(usage_cost(1_000, 1_000, Some(&hint)), 0.0);
        let hint = CostHint::new(f64::INFINITY, f64::NEG_INFINITY);
        approx(usage_cost(1_000, 1_000, Some(&hint)), 0.0);
    }
}
