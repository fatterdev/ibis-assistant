//! WQ-8 A11: the settings detection caches.
//!
//! The production [`probe`] wrapper caches the Ollama/hardware probe for
//! [`DETECTION_CACHE_TTL`]; `invalidate_detection_cache` (called after a
//! successful settings apply) must force a fresh probe. A tiny loopback fake
//! Ollama counts the `/api/version` requests, so the assertions are
//! deterministic and never touch the network.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use axum::Router;
use ibis_core::config::default_config;
use ibis_settings::{
    invalidate_detection_cache, probe, settings_api_router, DetectionCache, DETECTION_CACHE_TTL,
};
use tower::ServiceExt;

/// The global detection caches are process-wide: serialize the tests that
/// touch them so `invalidate_detection_cache` cannot clear another test's
/// entry mid-assertion.
static CACHE_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A fake Ollama answering `/api/version` and counting the requests.
struct FakeOllama {
    base: String,
    hits: Arc<AtomicUsize>,
    shutdown: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

async fn spawn_fake_ollama() -> FakeOllama {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let app = Router::new().route(
        "/api/version",
        get(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                axum::Json(serde_json::json!({"version": "0.0.0-test"}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let shutdown = tokio_util::sync::CancellationToken::new();
    let shutdown_clone = shutdown.clone();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                shutdown_clone.cancelled().await;
            })
            .await;
    });
    FakeOllama {
        base: format!("http://127.0.0.1:{port}"),
        hits,
        shutdown,
        task,
    }
}

impl FakeOllama {
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.task).await;
    }
}

async fn get_settings(router: Router) -> (StatusCode, serde_json::Value) {
    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/settings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// The cache primitive: reuse within the TTL, recompute after expiry and after
/// an explicit invalidation, and keep distinct keys distinct.
#[test]
fn ttl_cache_reuses_within_ttl_and_recomputes_after_expiry() {
    assert_eq!(DETECTION_CACHE_TTL, Duration::from_secs(10));

    let cache: DetectionCache<usize> = DetectionCache::new(Duration::from_millis(80));
    let calls = AtomicUsize::new(0);
    let bump = || calls.fetch_add(1, Ordering::SeqCst) + 1;

    assert_eq!(cache.get_or_insert_with("ollama", &bump), 1);
    assert_eq!(cache.get_or_insert_with("ollama", &bump), 1);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a second call within the TTL must not recompute"
    );

    // A different key is a different entry.
    assert_eq!(cache.get_or_insert_with("other", &bump), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(cache.get_or_insert_with("ollama", &bump), 3);
    assert_eq!(calls.load(Ordering::SeqCst), 3, "TTL expiry must recompute");

    cache.invalidate();
    assert_eq!(cache.get_or_insert_with("ollama", &bump), 4);
    assert_eq!(calls.load(Ordering::SeqCst), 4, "invalidate must recompute");
}

/// The production `probe` wrapper: two probes of the same endpoint within the
/// TTL hit the fake Ollama once; `invalidate_detection_cache` forces the
/// second request.
#[tokio::test]
async fn probe_is_cached_until_invalidated() {
    let _guard = CACHE_SERIAL.lock().await;
    let fake = spawn_fake_ollama().await;
    invalidate_detection_cache();

    let first = probe(&fake.base).await;
    assert!(
        first.ollama_reachable,
        "fake Ollama must answer /api/version"
    );
    assert_eq!(fake.hits(), 1);

    let second = probe(&fake.base).await;
    assert!(second.ollama_reachable);
    assert_eq!(
        fake.hits(),
        1,
        "a second probe within the TTL must reuse the cached report"
    );

    // A trailing slash is the same endpoint (the HTTP probe trims it), so it
    // must reuse the same cache entry.
    let _ = probe(&format!("{}/", fake.base)).await;
    assert_eq!(fake.hits(), 1);

    invalidate_detection_cache();
    let third = probe(&fake.base).await;
    assert!(third.ollama_reachable);
    assert_eq!(
        fake.hits(),
        2,
        "invalidate_detection_cache must force a fresh probe"
    );

    invalidate_detection_cache();
    fake.stop().await;
}

/// The GET path uses the cached probe wrapper: two `GET /api/v1/settings`
/// within the TTL probe the configured Ollama once, and the invalidation the
/// settings apply performs forces a fresh request.
#[tokio::test]
async fn settings_get_probes_ollama_once_per_ttl() {
    let _guard = CACHE_SERIAL.lock().await;
    let fake = spawn_fake_ollama().await;

    let mut cfg = default_config();
    cfg.ai.embedding.url = fake.base.clone();
    let router = settings_api_router(Arc::new(RwLock::new(cfg)), None);
    invalidate_detection_cache();

    let (status, body) = get_settings(router.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fake.hits(), 1, "first GET probes the fake Ollama: {body}");

    let (status, _) = get_settings(router.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        fake.hits(),
        1,
        "a second GET within the TTL must reuse the cached probe"
    );

    invalidate_detection_cache();
    let (status, _) = get_settings(router).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        fake.hits(),
        2,
        "the settings-apply invalidation must force a fresh probe"
    );

    invalidate_detection_cache();
    fake.stop().await;
}
