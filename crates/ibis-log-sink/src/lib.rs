//! WQ-11 T3.1 - log producer sink.
//!
//! A small, dependency-light producer for the Ibis async log-ingestion
//! endpoint. It provides:
//!
//! - a `tracing_subscriber::Layer` ([`LogSink::layer`]);
//! - a `log::Log` adapter ([`LogSink::logger`]);
//! - a bounded in-memory queue with drop-oldest backpressure;
//! - batching, gzip, `Idempotency-Key`, retry/backoff with `Retry-After`;
//! - automatic `version_ref` from build metadata, emitted as the synthetic
//!   header line the analyzer's layer 3 reads.
//!
//! The producer never blocks the application: enqueue is a mutex push, the
//! HTTP work happens on a dedicated thread. A failed batch is retried with
//! the same idempotency key and then dropped (the producer is not a durable
//! store; the file/spool remains the durable channel).
//!
//! ```no_run
//! use ibis_log_sink::{LogSink, LogSinkConfig};
//! use tracing_subscriber::layer::SubscriberExt;
//! use tracing_subscriber::util::SubscriberInitExt;
//!
//! let sink = LogSink::new(LogSinkConfig {
//!     endpoint: "http://127.0.0.1:3032".into(),
//!     api_key: "secret".into(),
//!     project: "acme/api".into(),
//!     source: "orders.log".into(),
//!     ..Default::default()
//! }).expect("sink");
//!
//! tracing_subscriber::registry()
//!     .with(sink.layer())
//!     .init();
//! tracing::info!(order_id = 42, "order accepted");
//! sink.flush();
//! ```

pub mod config;
pub mod format;
pub mod http;
pub mod sink;

pub use config::{LogSinkConfig, SinkStats};
pub use http::{gzip_bytes, ingest_url, HttpBatchSender};
pub use sink::{
    ship_reader, BatchSender, LogSink, LogSinkLayer, LogSinkLogger, SendError, ShipReport,
    SinkError,
};
