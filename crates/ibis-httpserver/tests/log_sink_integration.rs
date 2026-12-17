//! WQ-11 T3.1/T3.2 - the producer sink against the real async endpoint.
//!
//! The fake `LogIngestSink` proves the wire contract without a DB, analyzer or
//! AI provider: headers, gzip, NDJSON, version header and the 202 path.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ibis_core::config::Config;
use ibis_httpserver::{log_ingest_with_sink, LogIngestBatch, LogIngestSink};
use ibis_log_sink::{LogSink, LogSinkConfig};

struct RecordingSink {
    batches: Arc<Mutex<Vec<LogIngestBatch>>>,
}

#[async_trait]
impl LogIngestSink for RecordingSink {
    async fn ingest(&self, batch: LogIngestBatch) -> Result<(), String> {
        self.batches.lock().unwrap().push(batch);
        Ok(())
    }
}

#[tokio::test]
async fn sink_posts_a_batch_to_the_real_endpoint() {
    let mut config = Config::default();
    config.log_ingestion.http.enabled = true;
    config.log_ingestion.http.mode = "async".to_string();
    config.log_ingestion.http.api_key = "secret".to_string();

    let batches = Arc::new(Mutex::new(Vec::new()));
    let app = log_ingest_with_sink(
        Arc::new(config),
        Arc::new(RecordingSink {
            batches: batches.clone(),
        }),
        Some(16),
    );
    let app = axum::Router::new().nest("/api/v1/logs", app);
    let (address_tx, address_rx) = std::sync::mpsc::channel();
    let _server = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("server runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("tokio listener");
            let address = listener.local_addr().expect("address");
            address_tx.send(address).expect("send address");
            axum::serve(listener, app).await.expect("serve");
        });
    });
    let address = address_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("server address");
    std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2))
        .expect("server reachable");

    let (stats_tx, stats_rx) = std::sync::mpsc::channel();
    let sink_thread = std::thread::spawn(move || {
        let sink = LogSink::new(LogSinkConfig {
            endpoint: format!("http://{address}"),
            api_key: "secret".to_string(),
            project: "acme/api".to_string(),
            source: "orders.log".to_string(),
            version_ref: Some("1.2.3".to_string()),
            batch_size: 2,
            flush_interval: Duration::from_millis(10),
            queue_capacity: 8,
            timeout: Duration::from_secs(2),
            gzip: true,
            drop_oldest: true,
            retries: 2,
        })
        .expect("sink");
        assert!(sink.send_line("ERROR payment failed"));
        assert!(sink.send_line("INFO order accepted"));
        sink.flush();
        let stats = sink.shutdown();
        let _ = stats_tx.send(stats);
    });
    let stats = stats_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("stats");
    sink_thread.join().expect("sink thread");
    assert_eq!(stats.sent, 2, "{stats:?}");
    assert_eq!(stats.errors, 0, "{stats:?}");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while batches.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let batches = batches.lock().unwrap();
    assert_eq!(batches.len(), 1, "{batches:?}");
    let batch = &batches[0];
    assert_eq!(batch.project, "acme/api");
    assert_eq!(batch.source, "orders.log");
    assert!(
        batch
            .lines
            .iter()
            .any(|line| line.contains("version=1.2.3")),
        "{batch:?}"
    );
    assert!(
        batch
            .lines
            .iter()
            .any(|line| line.contains("ERROR payment failed")),
        "{batch:?}"
    );
    assert!(
        batch
            .lines
            .iter()
            .any(|line| line.contains("INFO order accepted")),
        "{batch:?}"
    );
}
