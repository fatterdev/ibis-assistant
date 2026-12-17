//! HTTP NDJSON sender for the WQ-11 async ingest endpoint.

use std::io::Write;
use std::time::Duration;

use flate2::write::GzEncoder;
use flate2::Compression;

use crate::config::LogSinkConfig;
use crate::sink::{BatchSender, SendError, SinkError};

/// Blocking HTTP sender. One request per batch; the worker retries with the
/// same `Idempotency-Key`.
pub struct HttpBatchSender {
    client: reqwest::blocking::Client,
}

impl HttpBatchSender {
    pub fn new(timeout: Duration) -> Result<Self, SinkError> {
        let client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| SinkError::Http(error.to_string()))?;
        Ok(HttpBatchSender { client })
    }
}

impl BatchSender for HttpBatchSender {
    fn send(
        &self,
        config: &LogSinkConfig,
        idempotency_key: &str,
        body: &str,
    ) -> Result<(), SendError> {
        let url = ingest_url(&config.endpoint);
        let payload = if config.gzip {
            gzip_bytes(body).map_err(SendError::transport)?
        } else {
            body.as_bytes().to_vec()
        };

        let mut request = self
            .client
            .post(&url)
            .header("X-Ibis-Project", &config.project)
            .header("X-Ibis-Source", &config.source)
            .header("Idempotency-Key", idempotency_key)
            .header("Content-Type", "application/x-ndjson")
            .header("Accept", "application/json")
            .header(
                "User-Agent",
                concat!("ibis-log-sink/", env!("CARGO_PKG_VERSION")),
            )
            .body(payload);
        if !config.api_key.trim().is_empty() {
            request = request.header("X-API-Key", &config.api_key);
        }
        if config.gzip {
            request = request.header("Content-Encoding", "gzip");
        }

        let response = request.send().map_err(|error| {
            let mut message = format!("{error}");
            let mut source = std::error::Error::source(&error);
            while let Some(cause) = source {
                message.push_str(" / ");
                message.push_str(&cause.to_string());
                source = cause.source();
            }
            SendError::transport(message)
        })?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(parse_retry_after);
        let body = response.text().unwrap_or_default();
        Err(SendError::http(
            status.as_u16(),
            body.chars().take(512).collect::<String>(),
            retry_after,
        ))
    }
}

/// Base URL or full endpoint -> the `/api/v1/logs/ingest` URL.
pub fn ingest_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.ends_with("/api/v1/logs/ingest") || trimmed.ends_with("/api/v1/logs/stream") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/api/v1/logs/ingest")
    }
}

/// gzip one NDJSON body.
pub fn gzip_bytes(body: &str) -> Result<Vec<u8>, String> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(body.as_bytes())
        .map_err(|error| error.to_string())?;
    encoder.finish().map_err(|error| error.to_string())
}

fn parse_retry_after(value: &str) -> Option<Duration> {
    value
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
        .map(|value| value.min(Duration::from_secs(30)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_shapes_resolve_to_ingest() {
        assert_eq!(
            ingest_url("http://127.0.0.1:3032"),
            "http://127.0.0.1:3032/api/v1/logs/ingest"
        );
        assert_eq!(
            ingest_url("http://127.0.0.1:3032/"),
            "http://127.0.0.1:3032/api/v1/logs/ingest"
        );
        assert_eq!(
            ingest_url("http://127.0.0.1:3032/api/v1/logs/ingest"),
            "http://127.0.0.1:3032/api/v1/logs/ingest"
        );
        assert_eq!(
            ingest_url("https://team.example/api/v1/logs/stream"),
            "https://team.example/api/v1/logs/stream"
        );
    }

    #[test]
    fn retry_after_is_bounded() {
        assert_eq!(parse_retry_after("1"), Some(Duration::from_secs(1)));
        assert_eq!(parse_retry_after("999"), Some(Duration::from_secs(30)));
        assert_eq!(parse_retry_after("soon"), None);
    }
}
