//! Async log ingestion endpoints (WQ-11 `T1.1`).
//!
//! Contract:
//! - `POST /api/v1/logs/ingest` and `POST /api/v1/logs/stream` accept a JSON
//!   array of strings or NDJSON text lines, enqueue one bounded batch and
//!   return `202 {batch_id, accepted, dropped}`. **No analysis runs inline.**
//! - `GET /api/v1/logs/stats` returns the ingest counters.
//! - 405 non-POST (ingest/stream) / non-GET (stats);
//! - 403 when `log_ingestion.http.enabled=false` or `http.mode=sync`;
//! - 401 missing/unknown key (the legacy `http.api_key` or a `keys[]` entry);
//! - 400 malformed JSON / non-string array element;
//! - 413 body > `stream.max_body`, line > `stream.max_line` or batch >
//!   `stream.max_batch` (`0` = unbounded);
//! - 429 queue full or per-key rate limit, always with `Retry-After: 1`;
//! - 503 queue closed (the worker is gone).
//!
//! The request is only an acceptance boundary: [`LogIngestSink`] is the seam
//! that receives accepted batches asynchronously. The default sink reuses the
//! upload analyzer and notifier; `T1.2` adds [`LogIngestWriter`], the inline
//! durable seam used when `log_ingestion.spool.mode=spool`: the request gets
//! its 202 only after the spool `.ready` file is durable, and a quota/IO
//! failure answers 503. `T1.3` moves the analysis to the watcher that tails
//! `logs_root/_ingest`.
//!
//! `Idempotency-Key` is echoed as `batch_id` (sanitized, bounded); `T1.4`
//! dedupes it through `log_ingest_batch`: a replay returns the stored 202
//! (`replayed: true`), a concurrent in-flight request answers 409 with
//! `Retry-After: 1`, and a failed write releases the ledger row for a retry.
//!
//! `http.mode=sync` (the default) keeps the legacy `/upload` path; the server
//! mounts this router only in `mode=async`, and the handler re-checks the mode
//! so a manually mounted router cannot bypass the flag.

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;

use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use ibis_ai::Client;
use ibis_core::config::{Config, LogHttpMode, LogSpoolMode};
use ibis_db::executor::Executor;
use ibis_ingest_logs::spool::{Spool, DEFAULT_DRAIN_INTERVAL};
use ibis_ingest_logs::{BatchStore, DedupeBegin, LogIngestDedupe, Notifier};
use serde::Serialize;
use serde_json::json;
use tokio::sync::mpsc;

use crate::upload::{
    build_log_report, read_body_capped, urldecode, IngestAnalyzer, LogUploadAnalyzer,
};

/// Default number of accepted batches buffered before the queue answers 429.
pub const DEFAULT_INGEST_QUEUE_BATCHES: usize = 256;

/// Maximum accepted length of a project/source identifier.
const MAX_IDENTIFIER_CHARS: usize = 128;

/// One accepted batch handed to the sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogIngestBatch {
    pub batch_id: String,
    pub project: String,
    pub source: String,
    pub lines: Vec<String>,
}

/// The asynchronous sink seam. Accepted batches are delivered in order by one
/// worker; a sink error is counted in `/stats` and logged, never returned to
/// the producer (the request already got its 202).
#[async_trait::async_trait]
pub trait LogIngestSink: Send + Sync {
    async fn ingest(&self, batch: LogIngestBatch) -> Result<(), String>;
}

/// Default sink: background analysis through the upload analyzer seam, plus
/// the same notifier digest the synchronous upload path queues.
pub struct AnalyzerSink {
    cfg: Arc<Config>,
    analyzer: Arc<dyn LogUploadAnalyzer>,
    notifier_db: Option<Arc<dyn Executor>>,
}

impl AnalyzerSink {
    pub fn new(
        cfg: Arc<Config>,
        analyzer: Arc<dyn LogUploadAnalyzer>,
        notifier_db: Option<Arc<dyn Executor>>,
    ) -> Self {
        AnalyzerSink {
            cfg,
            analyzer,
            notifier_db,
        }
    }
}

#[async_trait::async_trait]
impl LogIngestSink for AnalyzerSink {
    async fn ingest(&self, batch: LogIngestBatch) -> Result<(), String> {
        let anomalies = self
            .analyzer
            .analyze(&batch.project, &batch.source, &batch.lines)
            .await?;
        if !anomalies.is_empty() {
            let notifier = Notifier::new(self.cfg.clone(), self.notifier_db.clone());
            let max_severity = anomalies
                .iter()
                .map(|e| e.severity)
                .max()
                .unwrap_or_default();
            let report = build_log_report(
                "HTTP Ingest Log Report",
                &batch.project,
                &batch.source,
                &anomalies,
            );
            if let Err(e) = notifier
                .queue_notification(
                    &batch.project,
                    &batch.source,
                    anomalies.len(),
                    max_severity,
                    &report,
                )
                .await
            {
                tracing::warn!("Ingest notification failed: {e}");
            }
        }
        Ok(())
    }
}

/// The inline durable writer seam (WQ-11 `T1.2`). When present in the state,
/// an accepted batch is persisted **before** the 202: `Err` is a 503 with
/// `Retry-After: 1`, never a silent drop.
#[async_trait::async_trait]
pub trait LogIngestWriter: Send + Sync {
    async fn write(&self, batch: &LogIngestBatch) -> Result<(), String>;
}

/// Spool-backed writer: `log_ingestion.spool.mode=spool` writes each batch as
/// a durable `.ndjson.ready` file (see `ibis_ingest_logs::spool`). The
/// background drainer appends it to `logs_root/_ingest/<project>/<source>/`,
/// where the existing watcher tails it.
pub struct SpoolIngestWriter {
    spool: Arc<Spool>,
}

impl SpoolIngestWriter {
    pub fn new(spool: Arc<Spool>) -> Self {
        SpoolIngestWriter { spool }
    }

    /// The underlying spool (tests and ops tooling).
    pub fn spool(&self) -> &Arc<Spool> {
        &self.spool
    }
}

#[async_trait::async_trait]
impl LogIngestWriter for SpoolIngestWriter {
    async fn write(&self, batch: &LogIngestBatch) -> Result<(), String> {
        let spool = self.spool.clone();
        let project = batch.project.clone();
        let source = batch.source.clone();
        let batch_id = batch.batch_id.clone();
        let lines = batch.lines.clone();
        // File I/O on the blocking pool: the request still waits for the
        // durable `.ready` rename before the handler answers 202.
        match tokio::task::spawn_blocking(move || {
            spool.write_batch(&project, &source, &batch_id, &lines)
        })
        .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(format!("spool write task failed: {e}")),
        }
    }
}

/// Writer used when the spool could not be opened at startup: every ingest
/// answers 503 instead of silently degrading to the in-memory queue.
struct UnavailableWriter {
    reason: String,
}

#[async_trait::async_trait]
impl LogIngestWriter for UnavailableWriter {
    async fn write(&self, _batch: &LogIngestBatch) -> Result<(), String> {
        Err(self.reason.clone())
    }
}

/// Ingest counters exposed by `GET /api/v1/logs/stats`.
#[derive(Debug, Default)]
pub struct IngestStats {
    accepted_batches: AtomicU64,
    accepted_lines: AtomicU64,
    dropped_lines: AtomicU64,
    rejected_requests: AtomicU64,
    analyzed_batches: AtomicU64,
    analysis_errors: AtomicU64,
    spooled_batches: AtomicU64,
    write_errors: AtomicU64,
    duplicate_batches: AtomicU64,
    in_progress_batches: AtomicU64,
    queue_depth: AtomicUsize,
}

/// Serializable snapshot of [`IngestStats`].
#[derive(Debug, Clone, Serialize)]
pub struct IngestStatsSnapshot {
    pub mode: String,
    pub queue_capacity: usize,
    pub queue_depth: usize,
    pub accepted_batches: u64,
    pub accepted_lines: u64,
    pub dropped_lines: u64,
    pub rejected_requests: u64,
    pub analyzed_batches: u64,
    pub analysis_errors: u64,
    pub spooled_batches: u64,
    pub write_errors: u64,
    pub duplicate_batches: u64,
    pub in_progress_batches: u64,
}

impl IngestStats {
    fn snapshot(&self, capacity: usize) -> IngestStatsSnapshot {
        IngestStatsSnapshot {
            mode: LogHttpMode::Async.as_str().to_string(),
            queue_capacity: capacity,
            queue_depth: self.queue_depth.load(Ordering::SeqCst),
            accepted_batches: self.accepted_batches.load(Ordering::SeqCst),
            accepted_lines: self.accepted_lines.load(Ordering::SeqCst),
            dropped_lines: self.dropped_lines.load(Ordering::SeqCst),
            rejected_requests: self.rejected_requests.load(Ordering::SeqCst),
            analyzed_batches: self.analyzed_batches.load(Ordering::SeqCst),
            analysis_errors: self.analysis_errors.load(Ordering::SeqCst),
            spooled_batches: self.spooled_batches.load(Ordering::SeqCst),
            write_errors: self.write_errors.load(Ordering::SeqCst),
            duplicate_batches: self.duplicate_batches.load(Ordering::SeqCst),
            in_progress_batches: self.in_progress_batches.load(Ordering::SeqCst),
        }
    }
}

/// Fixed-window (one minute) per-key request limiter. Keyed by the index in
/// `log_ingestion.http.keys[]`, so the secret never enters the map.
#[derive(Debug, Default)]
struct RateLimiter {
    windows: Mutex<HashMap<usize, (u64, u32)>>,
}

impl RateLimiter {
    /// `true` when the request is allowed; `Some(retry_after_secs)` otherwise.
    fn check(&self, key_index: usize, limit: u32, now_secs: u64) -> Result<(), u64> {
        if limit == 0 {
            return Ok(());
        }
        let minute = now_secs / 60;
        let mut windows = match self.windows.lock() {
            Ok(windows) => windows,
            Err(poisoned) => poisoned.into_inner(),
        };
        let entry = windows.entry(key_index).or_insert((minute, 0));
        if entry.0 != minute {
            *entry = (minute, 0);
        }
        if entry.1 >= limit {
            return Err(60 - now_secs % 60);
        }
        entry.1 += 1;
        Ok(())
    }
}

#[derive(Clone)]
struct IngestState {
    cfg: Arc<Config>,
    queue: mpsc::Sender<LogIngestBatch>,
    /// Inline durable writer (spool mode); `None` = queue + [`LogIngestSink`].
    writer: Option<Arc<dyn LogIngestWriter>>,
    /// WQ-11 T1.4: `Idempotency-Key` ledger; `None` = no DB / flag off.
    dedupe: Option<Arc<dyn LogIngestDedupe>>,
    stats: Arc<IngestStats>,
    rate: Arc<RateLimiter>,
    capacity: usize,
}

// The state must satisfy axum's handler bounds; assert it next to the type so
// a future field cannot break the router with an opaque `Handler` error.
const _: fn() = || {
    fn assert_state<T: Clone + Send + Sync + 'static>() {}
    assert_state::<IngestState>();
};

/// Authentication outcome for one request.
enum AuthOutcome {
    /// The legacy unscoped `http.api_key` (no per-key rate limit).
    Legacy,
    /// A scoped `keys[]` entry.
    Scoped {
        index: usize,
        project: String,
        rate_limit: u32,
    },
    Denied,
}

fn authenticate(cfg: &Config, api_key: &str) -> AuthOutcome {
    if api_key.is_empty() {
        return AuthOutcome::Denied;
    }
    for (index, entry) in cfg.log_ingestion.http.keys.iter().enumerate() {
        let key = entry.key.get();
        if !key.is_empty() && key == api_key {
            return AuthOutcome::Scoped {
                index,
                project: entry.project.clone(),
                rate_limit: entry.rate_limit,
            };
        }
    }
    if !cfg.log_ingestion.http.api_key.is_empty() && cfg.log_ingestion.http.api_key == api_key {
        return AuthOutcome::Legacy;
    }
    AuthOutcome::Denied
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Builds the ingest router mounted at `/api/v1/logs` (paths `/ingest`,
/// `/stream`, `/stats`). Must be called inside a Tokio runtime: it spawns the
/// queue worker and, in spool mode, the spool drainer.
///
/// Writer selection (WQ-11 `T1.2`):
/// - `log_ingestion.spool.mode=spool` → [`SpoolIngestWriter`]: the batch is
///   durable (`.ready`) before the 202; the drainer replays it into
///   `logs_root/_ingest`. The legacy `/upload` analyzer is not involved.
/// - otherwise (`direct`, the default) → [`AnalyzerSink`] over the bounded
///   queue, exactly the `T1.1` contract.
///
/// A spool that cannot be opened keeps the endpoint mounted but every ingest
/// answers 503 (never a silent fallback to the lossy in-memory queue).
pub fn log_ingest_handler(
    cfg: Arc<Config>,
    db: Option<Arc<dyn Executor>>,
    ai: Option<Arc<Client>>,
) -> Router {
    // WQ-11 T1.4: one dedupe ledger per router, only when the flag is on and
    // the runtime actually has a DB. No DB = no dedupe (the spool path stays
    // DB-independent; the failure is logged once at boot).
    let dedupe = if cfg.log_ingestion.coordination.idempotency {
        match &db {
            Some(db) => {
                let (ttl, _, _) = cfg.log_ingestion.coordination.resolve();
                Some(Arc::new(BatchStore::new(db.clone(), ttl)) as Arc<dyn LogIngestDedupe>)
            }
            None => {
                tracing::warn!(
                    "Log ingest idempotency is enabled but the runtime has no DB; retries are not deduped"
                );
                None
            }
        }
    } else {
        None
    };
    if cfg.log_ingestion.spool.resolve_mode().0 == LogSpoolMode::Spool {
        return spool_ingest_router(cfg, dedupe);
    }
    let analyzer = Arc::new(IngestAnalyzer::new(cfg.clone(), db.clone(), ai));
    let sink = Arc::new(AnalyzerSink::new(cfg.clone(), analyzer, db));
    log_ingest_with_sink_and_dedupe(cfg, sink, None, dedupe)
}

/// Spool-mode wiring: open the spool, replay what a previous process left
/// behind (boot replay) and spawn the single background drainer.
fn spool_ingest_router(cfg: Arc<Config>, dedupe: Option<Arc<dyn LogIngestDedupe>>) -> Router {
    match Spool::from_config(&cfg) {
        Ok(spool) => {
            let spool = Arc::new(spool);
            match spool.drain_now() {
                Ok(outcome) if outcome.batches > 0 => tracing::info!(
                    "Log ingest spool replayed {} batches ({} lines) at boot",
                    outcome.batches,
                    outcome.lines
                ),
                Ok(_) => {}
                Err(e) => tracing::warn!("Log ingest spool boot replay failed: {e}"),
            }
            tracing::info!(
                "Log ingest spool writer enabled: {} -> {}",
                spool.spool_root().display(),
                spool.ingest_root().display()
            );
            spool.clone().spawn_drainer(DEFAULT_DRAIN_INTERVAL);
            let writer = Arc::new(SpoolIngestWriter::new(spool));
            log_ingest_with_writer_and_dedupe(cfg, writer, None, dedupe)
        }
        Err(e) => {
            tracing::error!("Log ingest spool unavailable; ingests will answer 503: {e}");
            let writer = Arc::new(UnavailableWriter {
                reason: format!("spool unavailable: {e}"),
            });
            log_ingest_with_writer_and_dedupe(cfg, writer, None, dedupe)
        }
    }
}

/// Test/wiring variant with an explicit sink and queue capacity.
pub fn log_ingest_with_sink(
    cfg: Arc<Config>,
    sink: Arc<dyn LogIngestSink>,
    capacity: Option<usize>,
) -> Router {
    log_ingest_with_sink_and_dedupe(cfg, sink, capacity, None)
}

/// [`log_ingest_with_sink`] plus the WQ-11 T1.4 dedupe ledger.
pub fn log_ingest_with_sink_and_dedupe(
    cfg: Arc<Config>,
    sink: Arc<dyn LogIngestSink>,
    capacity: Option<usize>,
    dedupe: Option<Arc<dyn LogIngestDedupe>>,
) -> Router {
    build_router(cfg, None, Some(sink), capacity, dedupe)
}

/// Test/wiring variant with an inline durable writer (spool mode). The
/// bounded queue stays allocated but is never used: every accepted batch is
/// written before the response.
pub fn log_ingest_with_writer(
    cfg: Arc<Config>,
    writer: Arc<dyn LogIngestWriter>,
    capacity: Option<usize>,
) -> Router {
    log_ingest_with_writer_and_dedupe(cfg, writer, capacity, None)
}

/// [`log_ingest_with_writer`] plus the WQ-11 T1.4 dedupe ledger.
pub fn log_ingest_with_writer_and_dedupe(
    cfg: Arc<Config>,
    writer: Arc<dyn LogIngestWriter>,
    capacity: Option<usize>,
    dedupe: Option<Arc<dyn LogIngestDedupe>>,
) -> Router {
    build_router(cfg, Some(writer), None, capacity, dedupe)
}

fn build_router(
    cfg: Arc<Config>,
    writer: Option<Arc<dyn LogIngestWriter>>,
    sink: Option<Arc<dyn LogIngestSink>>,
    capacity: Option<usize>,
    dedupe: Option<Arc<dyn LogIngestDedupe>>,
) -> Router {
    let capacity = capacity.unwrap_or(DEFAULT_INGEST_QUEUE_BATCHES).max(1);
    let (queue, receiver) = mpsc::channel(capacity);
    let stats = Arc::new(IngestStats::default());
    if let Some(sink) = sink {
        spawn_worker(receiver, sink, stats.clone());
    }
    let state = IngestState {
        cfg,
        queue,
        writer,
        dedupe,
        stats,
        rate: Arc::new(RateLimiter::default()),
        capacity,
    };
    Router::new()
        .route("/ingest", any(ingest_entry))
        .route("/stream", any(stream_entry))
        .route("/stats", any(stats_entry))
        .with_state(state)
}

fn spawn_worker(
    mut receiver: mpsc::Receiver<LogIngestBatch>,
    sink: Arc<dyn LogIngestSink>,
    stats: Arc<IngestStats>,
) {
    tokio::spawn(async move {
        while let Some(batch) = receiver.recv().await {
            stats.queue_depth.fetch_sub(1, Ordering::SeqCst);
            let batch_id = batch.batch_id.clone();
            match sink.ingest(batch).await {
                Ok(()) => {
                    stats.analyzed_batches.fetch_add(1, Ordering::SeqCst);
                }
                Err(e) => {
                    stats.analysis_errors.fetch_add(1, Ordering::SeqCst);
                    tracing::warn!("Async log ingest batch {batch_id} failed: {e}");
                }
            }
        }
    });
}

fn json_error(status: StatusCode, code: &str, message: &str, retry_after: Option<u64>) -> Response {
    let mut response = (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        json!({ "error": message, "code": code }).to_string(),
    )
        .into_response();
    if let Some(seconds) = retry_after {
        if let Ok(value) = header::HeaderValue::from_str(&seconds.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
    }
    response
}

fn method_not_allowed(allowed: &str) -> Response {
    let mut response = json_error(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        &format!("Method not allowed (use {allowed})"),
        None,
    );
    if let Ok(value) = header::HeaderValue::from_str(allowed) {
        response.headers_mut().insert(header::ALLOW, value);
    }
    response
}

fn rejected(st: &IngestState) -> Response {
    st.stats.rejected_requests.fetch_add(1, Ordering::SeqCst);
    json_error(
        StatusCode::TOO_MANY_REQUESTS,
        "queue_full",
        "Log ingest queue is full; retry shortly",
        Some(1),
    )
}

async fn ingest_entry(State(st): State<IngestState>, req: Request) -> Response {
    accept_batch(st, req).await
}

async fn stream_entry(State(st): State<IngestState>, req: Request) -> Response {
    accept_batch(st, req).await
}

fn header_string(headers: &axum::http::HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

async fn stats_entry(State(st): State<IngestState>, req: Request) -> Response {
    if req.method() != Method::GET {
        return method_not_allowed("GET");
    }
    if !st.cfg.log_ingestion.http.enabled {
        return json_error(
            StatusCode::FORBIDDEN,
            "ingest_disabled",
            "HTTP Log Ingestion is disabled in configuration",
            None,
        );
    }
    if st.cfg.log_ingestion.http.resolve_mode().0 != LogHttpMode::Async {
        return json_error(
            StatusCode::FORBIDDEN,
            "mode_sync",
            "Async log ingestion is disabled (log_ingestion.http.mode=sync)",
            None,
        );
    }
    let api_key = header_string(req.headers(), "x-api-key");
    if matches!(authenticate(&st.cfg, &api_key), AuthOutcome::Denied) {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Unauthorized: invalid or missing API key",
            None,
        );
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        json!(st.stats.snapshot(st.capacity)).to_string(),
    )
        .into_response()
}

/// One acceptance path shared by `/ingest` and `/stream`.
async fn accept_batch(st: IngestState, req: Request) -> Response {
    if req.method() != Method::POST {
        return method_not_allowed("POST");
    }
    if !st.cfg.log_ingestion.http.enabled {
        return json_error(
            StatusCode::FORBIDDEN,
            "ingest_disabled",
            "HTTP Log Ingestion is disabled in configuration",
            None,
        );
    }
    if st.cfg.log_ingestion.http.resolve_mode().0 != LogHttpMode::Async {
        return json_error(
            StatusCode::FORBIDDEN,
            "mode_sync",
            "Async log ingestion is disabled (log_ingestion.http.mode=sync)",
            None,
        );
    }

    let api_key = req
        .headers()
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let key_project = match authenticate(&st.cfg, &api_key) {
        AuthOutcome::Denied => {
            return json_error(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Unauthorized: invalid or missing API key",
                None,
            )
        }
        AuthOutcome::Legacy => String::new(),
        AuthOutcome::Scoped {
            index,
            project,
            rate_limit,
        } => {
            if let Err(retry_after) = st.rate.check(index, rate_limit, now_secs()) {
                st.stats.rejected_requests.fetch_add(1, Ordering::SeqCst);
                return json_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limited",
                    "Rate limit exceeded for this API key",
                    Some(retry_after.max(1)),
                );
            }
            project
        }
    };

    // Metadata: query parameters win over headers; a scoped key supplies the
    // project when the producer does not. Header values are copied before the
    // body await: holding `&Request` across it would make the future non-Send
    // (`Body` is `Send` but not `Sync`).
    let project_header = header_string(req.headers(), "x-ibis-project");
    let source_header = header_string(req.headers(), "x-ibis-source");
    let query = query_pairs(req.uri().query());
    let project = first_non_empty([
        query_value(&query, "project"),
        project_header,
        key_project,
        "HTTPIngest".to_string(),
    ]);
    let source = first_non_empty([
        query_value(&query, "source"),
        query_value(&query, "file_name"),
        source_header,
        "ingest.log".to_string(),
    ]);
    let project = normalize_identifier(&project, "HTTPIngest");
    let source = normalize_identifier(&source, "ingest.log");

    let idempotency_key = req
        .headers()
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);

    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();

    let max_body = st.cfg.log_ingestion.stream.max_body.max(1) as usize;
    let content_encoding = req
        .headers()
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let body = match read_body_capped(req.into_body(), max_body).await {
        Ok((body, false)) => body,
        Ok((_, true)) => {
            st.stats.rejected_requests.fetch_add(1, Ordering::SeqCst);
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                &format!("Request body exceeds {max_body} byte limit"),
                None,
            );
        }
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "body_read_failed",
                &e,
                None,
            )
        }
    };
    let body = if content_encoding == "gzip" {
        match decompress_gzip(&body, max_body) {
            Ok(body) => body,
            Err(GzipError::TooLarge) => {
                st.stats.rejected_requests.fetch_add(1, Ordering::SeqCst);
                return json_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "body_too_large",
                    &format!("Decompressed body exceeds {max_body} byte limit"),
                    None,
                );
            }
            Err(GzipError::Invalid) => {
                st.stats.rejected_requests.fetch_add(1, Ordering::SeqCst);
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "malformed_batch",
                    "Invalid gzip body",
                    None,
                );
            }
        }
    } else {
        body
    };

    let (lines, dropped) = match parse_lines(&body, &content_type) {
        Ok(parsed) => parsed,
        Err(message) => {
            st.stats.rejected_requests.fetch_add(1, Ordering::SeqCst);
            return json_error(StatusCode::BAD_REQUEST, "malformed_batch", &message, None);
        }
    };

    let max_batch = st.cfg.log_ingestion.stream.max_batch as usize;
    if max_batch > 0 && lines.len() > max_batch {
        st.stats.rejected_requests.fetch_add(1, Ordering::SeqCst);
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "batch_too_large",
            &format!("Batch has {} events, limit is {max_batch}", lines.len()),
            None,
        );
    }
    let max_line = st.cfg.log_ingestion.stream.max_line.max(1) as usize;
    if let Some((index, length)) = lines
        .iter()
        .enumerate()
        .find_map(|(index, line)| (line.len() > max_line).then_some((index, line.len())))
    {
        st.stats.rejected_requests.fetch_add(1, Ordering::SeqCst);
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "line_too_large",
            &format!("Line {} has {length} bytes, limit is {max_line}", index + 1),
            None,
        );
    }

    let (batch_id, explicit_key) = batch_id(idempotency_key);
    let accepted = lines.len();
    if accepted == 0 {
        st.stats.dropped_lines.fetch_add(dropped, Ordering::SeqCst);
        return accepted_response(&batch_id, 0, dropped);
    }

    let batch = LogIngestBatch {
        batch_id: batch_id.clone(),
        project,
        source,
        lines,
    };

    // WQ-11 T1.4: only an explicit `Idempotency-Key` is deduped (a generated
    // id is unique by construction). Fail-open when the ledger errors: losing
    // a log line because the dedupe table is unavailable is worse than a
    // possible retry duplicate.
    let dedupe_claim = if explicit_key {
        match st.dedupe.clone() {
            Some(dedupe) => match dedupe.begin(&batch_id, &batch.project, &batch.source).await {
                Ok(DedupeBegin::New) => Some(dedupe),
                Ok(DedupeBegin::Duplicate(stored)) => {
                    st.stats.duplicate_batches.fetch_add(1, Ordering::SeqCst);
                    return accepted_response_replayed(&batch_id, stored.accepted, stored.dropped);
                }
                Ok(DedupeBegin::InProgress) => {
                    st.stats.in_progress_batches.fetch_add(1, Ordering::SeqCst);
                    return json_error(
                        StatusCode::CONFLICT,
                        "batch_in_progress",
                        "A request with this Idempotency-Key is still in flight; retry shortly",
                        Some(1),
                    );
                }
                Err(e) => {
                    tracing::warn!("Log ingest idempotency check failed for {batch_id}: {e}");
                    None
                }
            },
            None => None,
        }
    } else {
        None
    };

    // Spool mode: persist before acknowledging (202 = durable `.ready`).
    if let Some(writer) = st.writer.clone() {
        return match writer.write(&batch).await {
            Ok(()) => {
                if let Some(dedupe) = &dedupe_claim {
                    if let Err(e) = dedupe.complete(&batch_id, accepted, dropped).await {
                        tracing::warn!("Log ingest idempotency complete failed: {e}");
                    }
                }
                st.stats.accepted_batches.fetch_add(1, Ordering::SeqCst);
                st.stats
                    .accepted_lines
                    .fetch_add(accepted as u64, Ordering::SeqCst);
                st.stats.dropped_lines.fetch_add(dropped, Ordering::SeqCst);
                st.stats.spooled_batches.fetch_add(1, Ordering::SeqCst);
                accepted_response(&batch_id, accepted, dropped)
            }
            Err(e) => {
                if let Some(dedupe) = &dedupe_claim {
                    let _ = dedupe.fail(&batch_id).await;
                }
                st.stats.rejected_requests.fetch_add(1, Ordering::SeqCst);
                st.stats.write_errors.fetch_add(1, Ordering::SeqCst);
                tracing::warn!("Log ingest batch {batch_id} was not persisted: {e}");
                json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "spool_unavailable",
                    "Log ingest spool is unavailable; retry shortly",
                    Some(1),
                )
            }
        };
    }

    match st.queue.try_send(batch) {
        Ok(()) => {
            if let Some(dedupe) = &dedupe_claim {
                if let Err(e) = dedupe.complete(&batch_id, accepted, dropped).await {
                    tracing::warn!("Log ingest idempotency complete failed: {e}");
                }
            }
            st.stats.accepted_batches.fetch_add(1, Ordering::SeqCst);
            st.stats
                .accepted_lines
                .fetch_add(accepted as u64, Ordering::SeqCst);
            st.stats.dropped_lines.fetch_add(dropped, Ordering::SeqCst);
            st.stats.queue_depth.fetch_add(1, Ordering::SeqCst);
            accepted_response(&batch_id, accepted, dropped)
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            if let Some(dedupe) = &dedupe_claim {
                let _ = dedupe.fail(&batch_id).await;
            }
            rejected(&st)
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            if let Some(dedupe) = &dedupe_claim {
                let _ = dedupe.fail(&batch_id).await;
            }
            json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "queue_closed",
                "Log ingest queue is unavailable",
                None,
            )
        }
    }
}

fn accepted_response(batch_id: &str, accepted: usize, dropped: u64) -> Response {
    accepted_response_body(batch_id, accepted, dropped, false)
}

fn accepted_response_replayed(batch_id: &str, accepted: usize, dropped: u64) -> Response {
    accepted_response_body(batch_id, accepted, dropped, true)
}

fn accepted_response_body(
    batch_id: &str,
    accepted: usize,
    dropped: u64,
    replayed: bool,
) -> Response {
    (
        StatusCode::ACCEPTED,
        [(header::CONTENT_TYPE, "application/json")],
        json!({
            "batch_id": batch_id,
            "accepted": accepted,
            "dropped": dropped,
            "replayed": replayed,
        })
        .to_string(),
    )
        .into_response()
}

/// Parses a JSON array of strings or NDJSON text lines. Blank lines are
/// dropped and counted; a non-string array element is a 400.
fn parse_lines(body: &[u8], content_type: &str) -> Result<(Vec<String>, u64), String> {
    let text = String::from_utf8_lossy(body);
    let is_json = content_type.contains("application/json");
    let is_ndjson = content_type.contains("ndjson");
    let looks_like_array = text.trim_start().starts_with('[');

    if is_json && !is_ndjson {
        if !looks_like_array {
            return Err("JSON batch must be an array of strings".to_string());
        }
        let values: Vec<serde_json::Value> =
            serde_json::from_str(&text).map_err(|e| format!("Failed to parse JSON body: {e}"))?;
        let mut lines = Vec::with_capacity(values.len());
        let mut dropped = 0u64;
        for value in values {
            let serde_json::Value::String(line) = value else {
                return Err("JSON batch elements must be strings".to_string());
            };
            let line = line.trim();
            if line.is_empty() {
                dropped += 1;
            } else {
                lines.push(line.to_string());
            }
        }
        return Ok((lines, dropped));
    }

    let mut lines = Vec::new();
    let mut dropped = 0u64;
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r').trim();
        if line.is_empty() {
            dropped += 1;
        } else {
            lines.push(line.to_string());
        }
    }
    Ok((lines, dropped))
}

fn batch_id(idempotency_key: Option<String>) -> (String, bool) {
    if let Some(key) = idempotency_key {
        let key = key.trim();
        let valid = !key.is_empty()
            && key.len() <= MAX_IDENTIFIER_CHARS
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if valid {
            return (key.to_string(), true);
        }
    }
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    (
        format!(
            "log_{}_{}",
            now_millis(),
            SEQUENCE.fetch_add(1, Ordering::SeqCst)
        ),
        false,
    )
}

/// Trims, bounds and defaults a project/source identifier. The identity keeps
/// its separators (the analyzer sanitizes the derived path separately, exactly
/// like the synchronous upload path); an empty value gets the documented
/// fallback.
fn normalize_identifier(value: &str, fallback: &str) -> String {
    let normalized: String = value.trim().chars().take(MAX_IDENTIFIER_CHARS).collect();
    if normalized.is_empty() || normalized == "." {
        fallback.to_string()
    } else {
        normalized
    }
}

fn query_pairs(query: Option<&str>) -> Vec<(String, String)> {
    query
        .map(|q| {
            q.split('&')
                .filter_map(|pair| pair.split_once('='))
                .map(|(key, value)| (key.to_string(), urldecode(value)))
                .collect()
        })
        .unwrap_or_default()
}

fn query_value(query: &[(String, String)], name: &str) -> String {
    query
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
        .unwrap_or_default()
}

fn first_non_empty<const N: usize>(values: [String; N]) -> String {
    values
        .into_iter()
        .find(|value| !value.trim().is_empty())
        .unwrap_or_default()
}

enum GzipError {
    Invalid,
    TooLarge,
}

fn decompress_gzip(body: &[u8], max_body: usize) -> Result<Vec<u8>, GzipError> {
    let mut decoder = GzDecoder::new(body);
    let mut output = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = decoder.read(&mut buffer).map_err(|_| GzipError::Invalid)?;
        if read == 0 {
            break;
        }
        if output.len() + read > max_body {
            return Err(GzipError::TooLarge);
        }
        output.extend_from_slice(&buffer[..read]);
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body as AxumBody;
    use ibis_core::config::LogIngestionKeyConfig;
    use ibis_ingest_logs::StoredBatch;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use tokio::sync::Notify;
    use tower::ServiceExt;

    /// Sink that records every delivered batch.
    struct RecordingSink {
        seen: Arc<Mutex<Vec<LogIngestBatch>>>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl LogIngestSink for RecordingSink {
        async fn ingest(&self, batch: LogIngestBatch) -> Result<(), String> {
            self.seen.lock().unwrap().push(batch);
            if self.fail {
                Err("analysis boom".to_string())
            } else {
                Ok(())
            }
        }
    }

    /// In-memory `LogIngestDedupe` with the same state machine as the DB
    /// ledger: absent -> pending -> accepted, or failed -> absent.
    #[derive(Default)]
    struct MemoryDedupe {
        states: Mutex<HashMap<String, FakeState>>,
        begins: AtomicUsize,
    }

    #[derive(Clone)]
    enum FakeState {
        Pending,
        Accepted(StoredBatch),
    }

    #[async_trait::async_trait]
    impl LogIngestDedupe for MemoryDedupe {
        async fn begin(
            &self,
            batch_id: &str,
            _project: &str,
            _source: &str,
        ) -> Result<DedupeBegin, String> {
            self.begins.fetch_add(1, Ordering::SeqCst);
            let mut states = self.states.lock().unwrap();
            match states.get(batch_id) {
                Some(FakeState::Pending) => Ok(DedupeBegin::InProgress),
                Some(FakeState::Accepted(stored)) => Ok(DedupeBegin::Duplicate(stored.clone())),
                None => {
                    states.insert(batch_id.to_string(), FakeState::Pending);
                    Ok(DedupeBegin::New)
                }
            }
        }

        async fn complete(
            &self,
            batch_id: &str,
            accepted: usize,
            dropped: u64,
        ) -> Result<(), String> {
            self.states.lock().unwrap().insert(
                batch_id.to_string(),
                FakeState::Accepted(StoredBatch { accepted, dropped }),
            );
            Ok(())
        }

        async fn fail(&self, batch_id: &str) -> Result<(), String> {
            self.states.lock().unwrap().remove(batch_id);
            Ok(())
        }
    }

    /// Writer that counts durable writes and records the batch ids.
    #[derive(Default)]
    struct RecordingWriter {
        writes: Mutex<Vec<String>>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl LogIngestWriter for RecordingWriter {
        async fn write(&self, batch: &LogIngestBatch) -> Result<(), String> {
            if self.fail {
                return Err("disk on fire".to_string());
            }
            self.writes.lock().unwrap().push(batch.batch_id.clone());
            Ok(())
        }
    }

    fn cfg(mode: &str) -> Arc<Config> {
        let mut config = Config::default();
        config.log_ingestion.http.enabled = true;
        config.log_ingestion.http.api_key = "secret-key".into();
        config.log_ingestion.http.mode = mode.into();
        Arc::new(config)
    }

    fn recording() -> (Arc<RecordingSink>, Arc<Mutex<Vec<LogIngestBatch>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        (
            Arc::new(RecordingSink {
                seen: seen.clone(),
                fail: false,
            }),
            seen,
        )
    }

    fn router(cfg: Arc<Config>, sink: Arc<dyn LogIngestSink>, capacity: Option<usize>) -> Router {
        log_ingest_with_sink(cfg, sink, capacity)
    }

    async fn post(
        app: Router,
        uri: &str,
        headers: &[(&str, &str)],
        body: impl Into<AxumBody>,
    ) -> Response {
        let mut builder = axum::http::Request::builder().method(Method::POST).uri(uri);
        for (key, value) in headers {
            builder = builder.header(*key, *value);
        }
        app.oneshot(builder.body(body.into()).unwrap())
            .await
            .unwrap()
    }

    async fn get(app: Router, uri: &str) -> Response {
        app.oneshot(
            axum::http::Request::builder()
                .method(Method::GET)
                .uri(uri)
                .body(AxumBody::empty())
                .unwrap(),
        )
        .await
        .unwrap()
    }

    async fn get_with_headers(app: Router, uri: &str, headers: &[(&str, &str)]) -> Response {
        let mut builder = axum::http::Request::builder().method(Method::GET).uri(uri);
        for (key, value) in headers {
            builder = builder.header(*key, *value);
        }
        app.oneshot(builder.body(AxumBody::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn body_json(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn wait_for_batches(seen: &Arc<Mutex<Vec<LogIngestBatch>>>, count: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if seen.lock().unwrap().len() >= count {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("sink did not receive the batch");
    }

    #[tokio::test]
    async fn gzip_body_is_accepted_and_delivered() {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;

        let (sink, seen) = recording();
        let app = router(cfg("async"), sink, None);
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(b"INFO one\nERROR two\n")
            .expect("gzip write");
        let compressed = encoder.finish().expect("gzip finish");
        let response = post(
            app,
            "/ingest?project=acme/api&source=orders.log",
            &[
                ("X-API-Key", "secret-key"),
                ("Content-Type", "application/x-ndjson"),
                ("Content-Encoding", "gzip"),
            ],
            compressed,
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        wait_for_batches(&seen, 1).await;
        let batches = seen.lock().unwrap();
        assert_eq!(batches[0].lines, vec!["INFO one", "ERROR two"]);
    }

    #[tokio::test]
    async fn invalid_gzip_is_a_400() {
        let (sink, _seen) = recording();
        let app = router(cfg("async"), sink, None);
        let response = post(
            app,
            "/ingest?project=acme/api&source=orders.log",
            &[
                ("X-API-Key", "secret-key"),
                ("Content-Type", "application/x-ndjson"),
                ("Content-Encoding", "gzip"),
            ],
            "not a gzip body",
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn json_array_is_accepted_and_delivered() {
        let (sink, seen) = recording();
        let app = router(cfg("async"), sink, None);
        let response = post(
            app,
            "/ingest?project=acme/api&source=orders.log",
            &[
                ("X-API-Key", "secret-key"),
                ("Content-Type", "application/json"),
            ],
            r#"["line one","  line two  ",""]"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = body_json(response).await;
        assert_eq!(body["accepted"], 2);
        assert_eq!(body["dropped"], 1);
        assert!(body["batch_id"].as_str().unwrap().starts_with("log_"));

        wait_for_batches(&seen, 1).await;
        let batches = seen.lock().unwrap();
        assert_eq!(batches[0].project, "acme/api");
        assert_eq!(batches[0].source, "orders.log");
        assert_eq!(batches[0].lines, vec!["line one", "line two"]);
    }

    #[tokio::test]
    async fn ndjson_stream_is_accepted() {
        let (sink, seen) = recording();
        let app = router(cfg("async"), sink, None);
        let response = post(
            app,
            "/stream?source=app.log",
            &[
                ("X-API-Key", "secret-key"),
                ("Content-Type", "application/x-ndjson"),
            ],
            "one\r\n\ntwo\n",
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = body_json(response).await;
        assert_eq!(body["accepted"], 2);
        assert_eq!(body["dropped"], 2);

        wait_for_batches(&seen, 1).await;
        let batches = seen.lock().unwrap();
        assert_eq!(batches[0].source, "app.log");
        assert_eq!(batches[0].lines, vec!["one", "two"]);
    }

    #[tokio::test]
    async fn sync_mode_is_rejected() {
        let (sink, _) = recording();
        let app = router(cfg("sync"), sink, None);
        let response = post(app, "/ingest", &[("X-API-Key", "secret-key")], "line").await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(body_json(response).await["code"], "mode_sync");
    }

    #[tokio::test]
    async fn disabled_and_unauthorized() {
        let mut config = (*cfg("async")).clone();
        config.log_ingestion.http.enabled = false;
        let (sink, _) = recording();
        let response = post(
            router(Arc::new(config), sink, None),
            "/ingest",
            &[("X-API-Key", "secret-key")],
            "line",
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let (sink, _) = recording();
        let response = post(router(cfg("async"), sink, None), "/ingest", &[], "line").await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let (sink, _) = recording();
        let response = post(
            router(cfg("async"), sink, None),
            "/ingest",
            &[("X-API-Key", "wrong")],
            "line",
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Stats is an ops surface but still requires the ingest key.
        let (sink, _) = recording();
        let response = get(router(cfg("async"), sink, None), "/stats").await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn scoped_key_binds_project_and_rate_limits() {
        let mut config = (*cfg("async")).clone();
        config.log_ingestion.http.keys = vec![LogIngestionKeyConfig {
            key: ibis_core::config::Redacted::new("scoped-key".to_string()),
            project: "acme/web".into(),
            rate_limit: 1,
        }];
        let (sink, seen) = recording();
        let app = router(Arc::new(config), sink, None);
        let response = post(
            app.clone(),
            "/ingest",
            &[("X-API-Key", "scoped-key")],
            "line",
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        wait_for_batches(&seen, 1).await;
        assert_eq!(seen.lock().unwrap()[0].project, "acme/web");

        // The second request in the same minute hits the per-key limit.
        let response = post(app, "/ingest", &[("X-API-Key", "scoped-key")], "line").await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().get(header::RETRY_AFTER).is_some());
        assert_eq!(body_json(response).await["code"], "rate_limited");
    }

    #[tokio::test]
    async fn limits_reject_body_line_and_batch() {
        let mut config = (*cfg("async")).clone();
        config.log_ingestion.stream.max_body = 8;
        let (sink, _) = recording();
        let response = post(
            router(Arc::new(config), sink, None),
            "/ingest",
            &[("X-API-Key", "secret-key")],
            "0123456789",
        )
        .await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body_json(response).await["code"], "body_too_large");

        let mut config = (*cfg("async")).clone();
        config.log_ingestion.stream.max_line = 3;
        let (sink, _) = recording();
        let response = post(
            router(Arc::new(config), sink, None),
            "/ingest",
            &[("X-API-Key", "secret-key")],
            "four",
        )
        .await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body_json(response).await["code"], "line_too_large");

        let mut config = (*cfg("async")).clone();
        config.log_ingestion.stream.max_batch = 1;
        let (sink, _) = recording();
        let response = post(
            router(Arc::new(config), sink, None),
            "/ingest",
            &[("X-API-Key", "secret-key")],
            "one\ntwo",
        )
        .await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body_json(response).await["code"], "batch_too_large");
    }

    #[tokio::test]
    async fn malformed_json_and_methods() {
        let (sink, _) = recording();
        let app = router(cfg("async"), sink, None);
        let response = post(
            app.clone(),
            "/ingest",
            &[
                ("X-API-Key", "secret-key"),
                ("Content-Type", "application/json"),
            ],
            "[not json",
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = get(app.clone(), "/ingest").await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers().get(header::ALLOW).unwrap(), "POST");

        let response = post(app, "/stats", &[("X-API-Key", "secret-key")], "").await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn queue_full_answers_429() {
        /// Sink that blocks until released, so the queue can be filled.
        struct BlockingSink {
            started: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl LogIngestSink for BlockingSink {
            async fn ingest(&self, _batch: LogIngestBatch) -> Result<(), String> {
                self.started.notify_one();
                self.release.notified().await;
                Ok(())
            }
        }

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let sink = Arc::new(BlockingSink {
            started: started.clone(),
            release: release.clone(),
        });
        let app = router(cfg("async"), sink, Some(1));

        let first = post(
            app.clone(),
            "/ingest",
            &[("X-API-Key", "secret-key")],
            "first",
        )
        .await;
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        started.notified().await;

        let second = post(
            app.clone(),
            "/ingest",
            &[("X-API-Key", "secret-key")],
            "second",
        )
        .await;
        assert_eq!(second.status(), StatusCode::ACCEPTED);

        let third = post(app, "/ingest", &[("X-API-Key", "secret-key")], "third").await;
        assert_eq!(third.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body_json(third).await["code"], "queue_full");
        release.notify_waiters();
    }

    #[tokio::test]
    async fn stats_report_counters() {
        let (sink, seen) = recording();
        let app = router(cfg("async"), sink, None);
        for body in ["one\ntwo", "three"] {
            let response = post(app.clone(), "/ingest", &[("X-API-Key", "secret-key")], body).await;
            assert_eq!(response.status(), StatusCode::ACCEPTED);
        }
        wait_for_batches(&seen, 2).await;
        let response = get_with_headers(app, "/stats", &[("X-API-Key", "secret-key")]).await;
        assert_eq!(response.status(), StatusCode::OK);
        let stats = body_json(response).await;
        assert_eq!(stats["mode"], "async");
        assert_eq!(stats["queue_capacity"], DEFAULT_INGEST_QUEUE_BATCHES);
        assert_eq!(stats["accepted_batches"], 2);
        assert_eq!(stats["accepted_lines"], 3);
        assert_eq!(stats["analyzed_batches"], 2);
        assert_eq!(stats["queue_depth"], 0);
    }

    #[tokio::test]
    async fn idempotency_key_becomes_the_batch_id() {
        let (sink, seen) = recording();
        let app = router(cfg("async"), sink, None);
        let response = post(
            app,
            "/ingest",
            &[("X-API-Key", "secret-key"), ("Idempotency-Key", "batch-42")],
            "line",
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(body_json(response).await["batch_id"], "batch-42");
        wait_for_batches(&seen, 1).await;
        assert_eq!(seen.lock().unwrap()[0].batch_id, "batch-42");
    }

    #[tokio::test]
    async fn idempotency_replay_returns_the_stored_counts_without_reenqueue() {
        let (sink, seen) = recording();
        let dedupe = Arc::new(MemoryDedupe::default());
        let app = log_ingest_with_sink_and_dedupe(
            cfg("async"),
            sink,
            None,
            Some(dedupe.clone() as Arc<dyn LogIngestDedupe>),
        );
        let headers = [("X-API-Key", "secret-key"), ("Idempotency-Key", "retry-1")];
        let first = post(app.clone(), "/ingest", &headers, "one\ntwo").await;
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        let body = body_json(first).await;
        assert_eq!(body["accepted"], 2);
        assert_eq!(body["replayed"], false);
        wait_for_batches(&seen, 1).await;

        let second = post(app.clone(), "/ingest", &headers, "one\ntwo").await;
        assert_eq!(second.status(), StatusCode::ACCEPTED);
        let body = body_json(second).await;
        assert_eq!(body["batch_id"], "retry-1");
        assert_eq!(body["accepted"], 2);
        assert_eq!(body["replayed"], true);
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "a replay must not enqueue a second batch"
        );

        let stats =
            body_json(get_with_headers(app, "/stats", &[("X-API-Key", "secret-key")]).await).await;
        assert_eq!(stats["accepted_batches"], 1);
        assert_eq!(stats["duplicate_batches"], 1);
        assert_eq!(stats["in_progress_batches"], 0);
    }

    #[tokio::test]
    async fn idempotency_in_progress_answers_409() {
        let (sink, seen) = recording();
        let dedupe = Arc::new(MemoryDedupe::default());
        let app = log_ingest_with_sink_and_dedupe(
            cfg("async"),
            sink,
            None,
            Some(dedupe.clone() as Arc<dyn LogIngestDedupe>),
        );
        let headers = [("X-API-Key", "secret-key"), ("Idempotency-Key", "slow-1")];
        // Simulate an in-flight owner without delivering a batch.
        dedupe
            .states
            .lock()
            .unwrap()
            .insert("slow-1".to_string(), FakeState::Pending);
        let response = post(app, "/ingest", &headers, "line").await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "1");
        assert_eq!(body_json(response).await["code"], "batch_in_progress");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn generated_batch_ids_skip_the_dedupe_ledger() {
        let (sink, seen) = recording();
        let dedupe = Arc::new(MemoryDedupe::default());
        let app = log_ingest_with_sink_and_dedupe(
            cfg("async"),
            sink,
            None,
            Some(dedupe.clone() as Arc<dyn LogIngestDedupe>),
        );
        for _ in 0..2 {
            let response = post(
                app.clone(),
                "/ingest",
                &[("X-API-Key", "secret-key")],
                "line",
            )
            .await;
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            assert_eq!(body_json(response).await["replayed"], false);
        }
        wait_for_batches(&seen, 2).await;
        assert_eq!(dedupe.begins.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn spool_mode_dedupes_before_the_durable_write() {
        let tree = TempTree::new("spool-dedupe");
        let cfg = spool_cfg(&tree, 0);
        let writer = Arc::new(RecordingWriter::default());
        let dedupe = Arc::new(MemoryDedupe::default());
        let app = log_ingest_with_writer_and_dedupe(
            cfg,
            writer.clone() as Arc<dyn LogIngestWriter>,
            None,
            Some(dedupe as Arc<dyn LogIngestDedupe>),
        );
        let headers = [
            ("X-API-Key", "secret-key"),
            ("Idempotency-Key", "spool-retry"),
        ];
        let first = post(app.clone(), "/ingest", &headers, "one").await;
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        assert_eq!(body_json(first).await["replayed"], false);
        let second = post(app, "/ingest", &headers, "one").await;
        assert_eq!(second.status(), StatusCode::ACCEPTED);
        assert_eq!(body_json(second).await["replayed"], true);
        assert_eq!(
            writer.writes.lock().unwrap().as_slice(),
            ["spool-retry".to_string()],
            "the replay must not write a second .ready batch"
        );
    }

    #[tokio::test]
    async fn analysis_errors_are_counted_not_returned() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::new(RecordingSink {
            seen: seen.clone(),
            fail: true,
        });
        let app = router(cfg("async"), sink, None);
        let response = post(
            app.clone(),
            "/ingest",
            &[("X-API-Key", "secret-key")],
            "line",
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        wait_for_batches(&seen, 1).await;
        // Wait for the worker to record the failure.
        let stats = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let response =
                    get_with_headers(app.clone(), "/stats", &[("X-API-Key", "secret-key")]).await;
                let stats = body_json(response).await;
                if stats["analysis_errors"] == 1 {
                    return stats;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("analysis error was not counted");
        assert_eq!(stats["analyzed_batches"], 0);
    }

    #[test]
    fn parse_lines_accepts_arrays_and_ndjson() {
        let (lines, dropped) =
            parse_lines(br#"["a"," b ",""]"#, "application/json").expect("array");
        assert_eq!(lines, vec!["a", "b"]);
        assert_eq!(dropped, 1);

        let (lines, dropped) = parse_lines(b"a\n\nb\r\n", "application/x-ndjson").expect("ndjson");
        assert_eq!(lines, vec!["a", "b"]);
        assert_eq!(dropped, 2);

        assert!(parse_lines(br#"[1]"#, "application/json").is_err());
        assert!(parse_lines(b"[not json", "application/json").is_err());
    }

    #[test]
    fn identifiers_are_trimmed_and_bounded() {
        assert_eq!(normalize_identifier("  acme/api  ", "fallback"), "acme/api");
        assert_eq!(normalize_identifier("  ", "fallback"), "fallback");
        assert_eq!(normalize_identifier(".", "fallback"), "fallback");
        let long = "x".repeat(300);
        assert_eq!(
            normalize_identifier(&long, "fallback").chars().count(),
            MAX_IDENTIFIER_CHARS
        );
    }

    // ---------------------------------------------------------------------
    // WQ-11 T1.2: spool mode (inline durable writer) vs direct mode (queue).
    // ---------------------------------------------------------------------

    /// Minimal temp-dir guard: `tempfile` is not a dev-dependency of this
    /// crate and the spool tests need a real filesystem tree.
    struct TempTree {
        path: PathBuf,
    }

    impl TempTree {
        fn new(tag: &str) -> Self {
            static SEQUENCE: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ibis-ingest-{}-{tag}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&path).unwrap();
            TempTree { path }
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn spool_cfg(tree: &TempTree, quota_bytes: u64) -> Arc<Config> {
        let mut config = (*cfg("async")).clone();
        config.logs_root = tree.path.join("logs").display().to_string();
        config.log_ingestion.spool.mode = "spool".into();
        config.log_ingestion.spool.dir = tree.path.join("spool").display().to_string();
        config.log_ingestion.spool.quota_bytes = quota_bytes;
        config.log_ingestion.spool.fsync = true;
        Arc::new(config)
    }

    fn spool_app(cfg: Arc<Config>) -> (Router, Arc<Spool>) {
        let spool = Arc::new(Spool::from_config(&cfg).unwrap());
        let writer = Arc::new(SpoolIngestWriter::new(spool.clone()));
        (log_ingest_with_writer(cfg, writer, None), spool)
    }

    fn ready_files(root: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let Ok(projects) = std::fs::read_dir(root) else {
            return files;
        };
        for project in projects.flatten() {
            let Ok(sources) = std::fs::read_dir(project.path()) else {
                continue;
            };
            for source in sources.flatten() {
                let Ok(batches) = std::fs::read_dir(source.path()) else {
                    continue;
                };
                for batch in batches.flatten() {
                    if batch
                        .file_name()
                        .to_string_lossy()
                        .ends_with(".ndjson.ready")
                    {
                        files.push(batch.path());
                    }
                }
            }
        }
        files.sort();
        files
    }

    #[tokio::test]
    async fn spool_mode_answers_202_after_the_ready_file() {
        let tree = TempTree::new("spool-202");
        let (app, spool) = spool_app(spool_cfg(&tree, 0));
        let response = post(
            app.clone(),
            "/ingest?project=acme/api&source=orders.log",
            &[("X-API-Key", "secret-key")],
            "one\ntwo",
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = body_json(response).await;
        assert_eq!(body["accepted"], 2);

        let ready = ready_files(spool.spool_root());
        assert_eq!(ready.len(), 1, "the batch must be durable before the 202");
        let content = std::fs::read_to_string(&ready[0]).unwrap();
        let decoded: Vec<String> = content
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(decoded, vec!["one", "two"]);
        assert_eq!(spool.pending_bytes(), content.len() as u64);
        assert!(spool
            .spool_root()
            .join("acme_api")
            .join("orders.log")
            .is_dir());

        let stats =
            body_json(get_with_headers(app, "/stats", &[("X-API-Key", "secret-key")]).await).await;
        assert_eq!(stats["spooled_batches"], 1);
        assert_eq!(stats["accepted_lines"], 2);
        assert_eq!(stats["queue_depth"], 0);
        assert_eq!(stats["analyzed_batches"], 0);
    }

    #[tokio::test]
    async fn spool_quota_answers_503_and_leaves_nothing() {
        let tree = TempTree::new("spool-quota");
        let (app, spool) = spool_app(spool_cfg(&tree, 1));
        let response = post(app, "/ingest", &[("X-API-Key", "secret-key")], "line").await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "1");
        assert_eq!(body_json(response).await["code"], "spool_unavailable");
        assert!(ready_files(spool.spool_root()).is_empty());
        assert_eq!(spool.pending_bytes(), 0);
    }

    #[tokio::test]
    async fn writer_failures_answer_503_and_are_counted() {
        struct FailingWriter;

        #[async_trait::async_trait]
        impl LogIngestWriter for FailingWriter {
            async fn write(&self, _batch: &LogIngestBatch) -> Result<(), String> {
                Err("disk on fire".to_string())
            }
        }

        let app = log_ingest_with_writer(cfg("async"), Arc::new(FailingWriter), None);
        let response = post(
            app.clone(),
            "/ingest",
            &[("X-API-Key", "secret-key")],
            "line",
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "1");
        let stats =
            body_json(get_with_headers(app, "/stats", &[("X-API-Key", "secret-key")]).await).await;
        assert_eq!(stats["write_errors"], 1);
        assert_eq!(stats["rejected_requests"], 1);
        assert_eq!(stats["spooled_batches"], 0);
    }

    #[tokio::test]
    async fn direct_mode_still_queues_and_never_spools() {
        let (sink, seen) = recording();
        let app = router(cfg("async"), sink, None);
        let response = post(
            app.clone(),
            "/ingest",
            &[("X-API-Key", "secret-key")],
            "line",
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        wait_for_batches(&seen, 1).await;
        let stats =
            body_json(get_with_headers(app, "/stats", &[("X-API-Key", "secret-key")]).await).await;
        assert_eq!(stats["spooled_batches"], 0);
        assert_eq!(stats["analyzed_batches"], 1);
    }

    #[tokio::test]
    async fn handler_selects_the_spool_and_drains_to_the_ingest_root() {
        let tree = TempTree::new("spool-handler");
        let mut config = (*spool_cfg(&tree, 0)).clone();
        config.log_ingestion.spool.rotate = "off".into();
        let app = log_ingest_handler(Arc::new(config), None, None);
        let response = post(
            app,
            "/ingest?project=acme&source=app.log",
            &[("X-API-Key", "secret-key")],
            "hello",
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let active = tree
            .path
            .join("logs")
            .join("_ingest")
            .join("acme")
            .join("app.log")
            .join("active.log");
        let content = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(content) = std::fs::read_to_string(&active) {
                    if content.contains("hello") {
                        return content;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the background drainer did not append the batch");
        assert_eq!(content, "hello\n");
    }
}
