//! WQ-11 T3.1 - producer configuration and counters.

use std::time::Duration;

/// Configuration for one `LogSink` (one project/source producer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogSinkConfig {
    /// Base URL (`http://127.0.0.1:3032`) or the full ingest endpoint.
    pub endpoint: String,
    /// `X-API-Key`; the endpoint's legacy key or a `keys[]` entry.
    pub api_key: String,
    /// `X-Ibis-Project`.
    pub project: String,
    /// `X-Ibis-Source`.
    pub source: String,
    /// Explicit `version_ref` (layer 1). `None` = resolve from the environment.
    pub version_ref: Option<String>,
    /// Lines per request (default 200).
    pub batch_size: usize,
    /// Maximum wait before a partial batch is flushed (default 1 s).
    pub flush_interval: Duration,
    /// Bounded in-memory queue (default 4096 lines).
    pub queue_capacity: usize,
    /// One HTTP request timeout (default 5 s).
    pub timeout: Duration,
    /// gzip the NDJSON body (default true).
    pub gzip: bool,
    /// Drop the oldest line when the queue is full (default true).
    pub drop_oldest: bool,
    /// Retry attempts after the first failure (default 3).
    pub retries: usize,
}

impl Default for LogSinkConfig {
    fn default() -> Self {
        LogSinkConfig {
            endpoint: "http://127.0.0.1:3030".to_string(),
            api_key: String::new(),
            project: "HTTPIngest".to_string(),
            source: "stdin.log".to_string(),
            version_ref: None,
            batch_size: 200,
            flush_interval: Duration::from_secs(1),
            queue_capacity: 4096,
            timeout: Duration::from_secs(5),
            gzip: true,
            drop_oldest: true,
            retries: 3,
        }
    }
}

impl LogSinkConfig {
    /// Validates the knobs that would otherwise produce a silent no-op.
    pub fn validate(&self) -> Result<(), String> {
        if self.endpoint.trim().is_empty() {
            return Err("endpoint is empty".to_string());
        }
        if self.project.trim().is_empty() {
            return Err("project is empty".to_string());
        }
        if self.source.trim().is_empty() {
            return Err("source is empty".to_string());
        }
        if self.batch_size == 0 {
            return Err("batch_size must be > 0".to_string());
        }
        if self.queue_capacity == 0 {
            return Err("queue_capacity must be > 0".to_string());
        }
        if self.timeout.is_zero() {
            return Err("timeout must be > 0".to_string());
        }
        if self.flush_interval.is_zero() {
            return Err("flush_interval must be > 0".to_string());
        }
        Ok(())
    }
}

/// Snapshot of the producer counters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SinkStats {
    /// Lines accepted into the queue.
    pub queued: u64,
    /// Lines sent successfully.
    pub sent: u64,
    /// Lines dropped because the queue was full (or after a permanent error).
    pub dropped: u64,
    /// Batches that exhausted their retries.
    pub errors: u64,
    /// Batches sent successfully.
    pub batches: u64,
}

impl SinkStats {
    pub fn merge(&self, other: &SinkStats) -> SinkStats {
        SinkStats {
            queued: self.queued + other.queued,
            sent: self.sent + other.sent,
            dropped: self.dropped + other.dropped,
            errors: self.errors + other.errors,
            batches: self.batches + other.batches,
        }
    }
}
