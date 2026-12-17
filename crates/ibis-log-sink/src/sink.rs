//! Bounded, non-blocking producer: a tracing Layer, a `log` adapter and a
//! background batch worker that posts NDJSON to the WQ-11 async endpoint.

use std::collections::VecDeque;
use std::io::BufRead;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::Subscriber;
use tracing_subscriber::layer::{Context, Layer};

use crate::config::{LogSinkConfig, SinkStats};
use crate::format;
use crate::http::HttpBatchSender;

/// A failed batch send. `retryable` drives the worker's bounded retry loop;
/// `retry_after` is the server hint (bounded to 30 s).
#[derive(Debug, Clone, thiserror::Error)]
#[error("send failed: {message}")]
pub struct SendError {
    pub status: Option<u16>,
    pub message: String,
    pub retry_after: Option<Duration>,
    pub retryable: bool,
}

impl SendError {
    pub fn transport(message: impl Into<String>) -> Self {
        SendError {
            status: None,
            message: message.into(),
            retry_after: None,
            retryable: true,
        }
    }

    pub fn http(status: u16, message: impl Into<String>, retry_after: Option<Duration>) -> Self {
        let retryable = matches!(status, 408 | 409 | 425 | 429) || (500..=599).contains(&status);
        SendError {
            status: Some(status),
            message: message.into(),
            retry_after,
            retryable,
        }
    }
}

/// Construction errors.
#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    #[error("invalid config: {0}")]
    Config(String),
    #[error("http client: {0}")]
    Http(String),
}

/// The transport seam; tests inject a recording/flaky sender.
pub trait BatchSender: Send + Sync {
    fn send(
        &self,
        config: &LogSinkConfig,
        idempotency_key: &str,
        body: &str,
    ) -> Result<(), SendError>;
}

struct AtomicStats {
    queued: AtomicU64,
    sent: AtomicU64,
    dropped: AtomicU64,
    errors: AtomicU64,
    batches: AtomicU64,
}

impl Default for AtomicStats {
    fn default() -> Self {
        AtomicStats {
            queued: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            batches: AtomicU64::new(0),
        }
    }
}

impl AtomicStats {
    fn snapshot(&self) -> SinkStats {
        SinkStats {
            queued: self.queued.load(Ordering::SeqCst),
            sent: self.sent.load(Ordering::SeqCst),
            dropped: self.dropped.load(Ordering::SeqCst),
            errors: self.errors.load(Ordering::SeqCst),
            batches: self.batches.load(Ordering::SeqCst),
        }
    }
}

struct QueueState {
    lines: VecDeque<String>,
    closed: bool,
}

struct SinkInner {
    config: LogSinkConfig,
    queue: Mutex<QueueState>,
    ready: Condvar,
    flushed: Condvar,
    stats: AtomicStats,
    in_flight: AtomicU64,
    version_header: Option<String>,
    sender: Arc<dyn BatchSender>,
}

impl SinkInner {
    fn push(&self, line: String) -> bool {
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        if queue.closed {
            self.stats.dropped.fetch_add(1, Ordering::SeqCst);
            return false;
        }
        if queue.lines.len() >= self.config.queue_capacity {
            self.stats.dropped.fetch_add(1, Ordering::SeqCst);
            if self.config.drop_oldest {
                queue.lines.pop_front();
            } else {
                return false;
            }
        }
        queue.lines.push_back(line);
        self.stats.queued.fetch_add(1, Ordering::SeqCst);
        self.ready.notify_one();
        true
    }

    fn next_batch(&self) -> Option<Vec<String>> {
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        while queue.lines.is_empty() && !queue.closed {
            let (guard, _) = self
                .ready
                .wait_timeout(queue, self.config.flush_interval)
                .unwrap_or_else(|error| error.into_inner());
            queue = guard;
        }
        if queue.lines.is_empty() {
            return None;
        }
        let take = queue.lines.len().min(self.config.batch_size);
        Some(queue.lines.drain(..take).collect())
    }

    fn body(&self, lines: &[String]) -> String {
        let mut body = String::new();
        if let Some(header) = &self.version_header {
            body.push_str(header);
            body.push('\n');
        }
        for line in lines {
            body.push_str(line.trim_end_matches(['\r', '\n']));
            body.push('\n');
        }
        body
    }

    fn flush(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        while (!queue.lines.is_empty() || self.in_flight.load(Ordering::SeqCst) > 0)
            && Instant::now() < deadline
        {
            let (guard, _) = self
                .flushed
                .wait_timeout(queue, Duration::from_millis(50))
                .unwrap_or_else(|error| error.into_inner());
            queue = guard;
        }
    }

    fn close(&self) {
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        queue.closed = true;
        self.ready.notify_all();
    }

    fn run_worker(self: Arc<Self>) {
        while let Some(lines) = self.next_batch() {
            let count = lines.len() as u64;
            self.in_flight.fetch_add(1, Ordering::SeqCst);
            let key = uuid::Uuid::new_v4().to_string();
            let body = self.body(&lines);
            let mut attempt = 0usize;
            loop {
                match self.sender.send(&self.config, &key, &body) {
                    Ok(()) => {
                        self.stats.sent.fetch_add(count, Ordering::SeqCst);
                        self.stats.batches.fetch_add(1, Ordering::SeqCst);
                        break;
                    }
                    Err(error) if attempt < self.config.retries && error.retryable => {
                        attempt += 1;
                        let delay = error
                            .retry_after
                            .unwrap_or_else(|| backoff(attempt))
                            .min(Duration::from_secs(30));
                        thread::sleep(delay);
                    }
                    Err(error) => {
                        self.stats.errors.fetch_add(1, Ordering::SeqCst);
                        self.stats.dropped.fetch_add(count, Ordering::SeqCst);
                        eprintln!(
                            "[ibis-log-sink] batch {key} failed after {attempt} retries: {error}"
                        );
                        break;
                    }
                }
            }
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            self.flushed.notify_all();
        }
    }
}

fn backoff(attempt: usize) -> Duration {
    let shift = attempt.saturating_sub(1).min(5) as u32;
    Duration::from_millis(250u64.saturating_mul(1u64 << shift))
}

/// One producer. Drop it (or call [`shutdown`](Self::shutdown)) to drain and
/// join the worker.
pub struct LogSink {
    inner: Arc<SinkInner>,
    worker: Option<JoinHandle<()>>,
}

impl LogSink {
    /// Builds the HTTP sender from the config timeout and starts the worker.
    pub fn new(config: LogSinkConfig) -> Result<Self, SinkError> {
        config.validate().map_err(SinkError::Config)?;
        let sender = Arc::new(HttpBatchSender::new(config.timeout)?);
        Self::with_sender(config, sender)
    }

    /// Test/wiring variant with an explicit sender.
    pub fn with_sender(
        config: LogSinkConfig,
        sender: Arc<dyn BatchSender>,
    ) -> Result<Self, SinkError> {
        config.validate().map_err(SinkError::Config)?;
        let version_header = format::resolve_version_header(config.version_ref.as_deref());
        let inner = Arc::new(SinkInner {
            config,
            queue: Mutex::new(QueueState {
                lines: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
            flushed: Condvar::new(),
            stats: AtomicStats::default(),
            in_flight: AtomicU64::new(0),
            version_header,
            sender,
        });
        let worker = {
            let inner = inner.clone();
            thread::Builder::new()
                .name("ibis-log-sink".to_string())
                .spawn(move || inner.run_worker())
                .map_err(|error| SinkError::Config(error.to_string()))?
        };
        Ok(LogSink {
            inner,
            worker: Some(worker),
        })
    }

    /// The `tracing` Layer (attach to a `tracing_subscriber::registry`).
    pub fn layer(&self) -> LogSinkLayer {
        LogSinkLayer {
            inner: self.inner.clone(),
        }
    }

    /// The `log` adapter (`log::set_boxed_logger`).
    pub fn logger(&self) -> LogSinkLogger {
        LogSinkLogger {
            inner: self.inner.clone(),
        }
    }

    /// Enqueue one line. `false` = dropped (closed queue or full without
    /// `drop_oldest`); the counter always records the outcome.
    pub fn send_line(&self, line: impl Into<String>) -> bool {
        self.inner.push(line.into())
    }

    /// Waits (bounded) until the queue and the in-flight batch are empty.
    pub fn flush(&self) {
        self.inner.flush(Duration::from_secs(10));
    }

    pub fn stats(&self) -> SinkStats {
        self.inner.stats.snapshot()
    }

    /// Drains the queue, joins the worker and returns the final counters.
    pub fn shutdown(mut self) -> SinkStats {
        self.inner.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.inner.stats.snapshot()
    }
}

impl Drop for LogSink {
    fn drop(&mut self) {
        self.inner.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// `tracing` Layer: every event becomes one line.
pub struct LogSinkLayer {
    inner: Arc<SinkInner>,
}

impl<S: Subscriber> Layer<S> for LogSinkLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _context: Context<'_, S>) {
        let _ = self.inner.push(format::format_tracing_event(event));
    }
}

/// `log` adapter: every record becomes one line.
pub struct LogSinkLogger {
    inner: Arc<SinkInner>,
}

impl log::Log for LogSinkLogger {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let _ = self.inner.push(format::format_log_record(record));
    }

    fn flush(&self) {
        self.inner.flush(Duration::from_secs(5));
    }
}

/// Result of one stdin/stdout shipping run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShipReport {
    pub lines: u64,
    pub stats: SinkStats,
}

/// Reads lines, enqueues them, flushes and returns the counters. The caller
/// owns the sink and should call `shutdown` for the final counters.
pub fn ship_reader<R: BufRead>(sink: &LogSink, mut reader: R) -> std::io::Result<ShipReport> {
    let mut lines = 0u64;
    let mut buffer = String::new();
    loop {
        buffer.clear();
        let read = reader.read_line(&mut buffer)?;
        if read == 0 {
            break;
        }
        let line = buffer.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            continue;
        }
        if sink.send_line(line.to_string()) {
            lines += 1;
        }
    }
    sink.flush();
    Ok(ShipReport {
        lines,
        stats: sink.stats(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tracing_subscriber::layer::SubscriberExt;

    struct RecordingSender {
        bodies: Mutex<Vec<String>>,
        keys: Mutex<Vec<String>>,
    }

    impl RecordingSender {
        fn new() -> Self {
            RecordingSender {
                bodies: Mutex::new(Vec::new()),
                keys: Mutex::new(Vec::new()),
            }
        }
    }

    impl BatchSender for RecordingSender {
        fn send(
            &self,
            _config: &LogSinkConfig,
            idempotency_key: &str,
            body: &str,
        ) -> Result<(), SendError> {
            self.bodies.lock().unwrap().push(body.to_string());
            self.keys.lock().unwrap().push(idempotency_key.to_string());
            Ok(())
        }
    }

    struct FlakySender {
        attempts: AtomicUsize,
        keys: Mutex<Vec<String>>,
        failures: usize,
    }

    impl BatchSender for FlakySender {
        fn send(
            &self,
            _config: &LogSinkConfig,
            idempotency_key: &str,
            _body: &str,
        ) -> Result<(), SendError> {
            self.keys.lock().unwrap().push(idempotency_key.to_string());
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            if attempt < self.failures {
                Err(SendError::http(500, "try again", None))
            } else {
                Ok(())
            }
        }
    }

    fn config() -> LogSinkConfig {
        LogSinkConfig {
            endpoint: "http://127.0.0.1:1".to_string(),
            project: "test".to_string(),
            source: "test.log".to_string(),
            batch_size: 3,
            flush_interval: Duration::from_millis(10),
            queue_capacity: 3,
            timeout: Duration::from_millis(100),
            gzip: false,
            drop_oldest: true,
            retries: 3,
            ..LogSinkConfig::default()
        }
    }

    #[test]
    fn queue_drops_oldest_and_keeps_latest() {
        let sender = Arc::new(RecordingSender::new());
        let sink = LogSink::with_sender(config(), sender.clone()).unwrap();
        for index in 0..5 {
            sink.send_line(format!("line-{index}"));
        }
        let stats = sink.shutdown();
        assert!(stats.dropped >= 2, "{stats:?}");
        let bodies = sender.bodies.lock().unwrap().join("\n");
        assert!(bodies.contains("line-4"), "{bodies}");
        assert!(!bodies.contains("line-0"), "{bodies}");
    }

    #[test]
    fn retries_reuse_the_idempotency_key() {
        let sender = Arc::new(FlakySender {
            attempts: AtomicUsize::new(0),
            keys: Mutex::new(Vec::new()),
            failures: 2,
        });
        let sink = LogSink::with_sender(config(), sender.clone()).unwrap();
        sink.send_line("one");
        let stats = sink.shutdown();
        assert_eq!(stats.batches, 1, "{stats:?}");
        let keys = sender.keys.lock().unwrap();
        assert_eq!(keys.len(), 3);
        assert!(keys.iter().all(|key| key == &keys[0]), "{keys:?}");
    }

    #[test]
    fn tracing_layer_formats_a_line() {
        let sender = Arc::new(RecordingSender::new());
        let sink = LogSink::with_sender(
            LogSinkConfig {
                batch_size: 1,
                ..config()
            },
            sender.clone(),
        )
        .unwrap();
        let subscriber = tracing_subscriber::registry().with(sink.layer());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(answer = 42, "hello from tracing");
        });
        sink.flush();
        sink.shutdown();
        let bodies = sender.bodies.lock().unwrap().join("\n");
        assert!(bodies.contains("hello from tracing"), "{bodies}");
        assert!(bodies.contains("answer=42"), "{bodies}");
    }

    #[test]
    fn log_adapter_formats_a_line() {
        let sender = Arc::new(RecordingSender::new());
        let sink = LogSink::with_sender(
            LogSinkConfig {
                batch_size: 1,
                ..config()
            },
            sender.clone(),
        )
        .unwrap();
        let logger = sink.logger();
        log::Log::log(
            &logger,
            &log::Record::builder()
                .args(format_args!("hello from log"))
                .level(log::Level::Warn)
                .target("sink-test")
                .build(),
        );
        sink.flush();
        sink.shutdown();
        let bodies = sender.bodies.lock().unwrap().join("\n");
        assert!(bodies.contains("hello from log"), "{bodies}");
        assert!(bodies.contains("WARN"), "{bodies}");
    }
}
