//! WQ-11 T3.1 - HTTP contract for the producer sink.
//!
//! A tiny TCP server captures the real request: headers, gzip body, NDJSON
//! lines. It also exercises the retry loop with the same idempotency key.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use flate2::read::GzDecoder;
use ibis_log_sink::{LogSink, LogSinkConfig};

#[derive(Debug, Clone)]
struct Captured {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn spawn_server(
    responses: Vec<(u16, &'static str)>,
) -> (String, thread::JoinHandle<Vec<Captured>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake server");
    let address = listener.local_addr().expect("fake server address");
    let handle = thread::spawn(move || {
        let mut captured = Vec::new();
        for (status, body) in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 1024];
            let header_end = loop {
                let read = stream.read(&mut chunk).unwrap_or(0);
                if read == 0 {
                    break None;
                }
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                    break Some(index);
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
            let mut lines = header_text.lines();
            let request_line = lines.next().unwrap_or_default().to_string();
            let mut headers = HashMap::new();
            for line in lines {
                if let Some((name, value)) = line.split_once(':') {
                    headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
                }
            }
            let length = headers
                .get("content-length")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            let mut body_bytes = buffer[header_end + 4..].to_vec();
            while body_bytes.len() < length {
                let read = stream.read(&mut chunk).unwrap_or(0);
                if read == 0 {
                    break;
                }
                body_bytes.extend_from_slice(&chunk[..read]);
            }
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();
            captured.push(Captured {
                method,
                path,
                headers,
                body: body_bytes,
            });
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
        captured
    });
    (format!("http://{address}"), handle)
}

fn config(endpoint: String) -> LogSinkConfig {
    LogSinkConfig {
        endpoint,
        api_key: "secret-key".to_string(),
        project: "acme/api".to_string(),
        source: "orders.log".to_string(),
        version_ref: Some("1.2.3".to_string()),
        batch_size: 1,
        flush_interval: Duration::from_millis(10),
        queue_capacity: 8,
        timeout: Duration::from_secs(2),
        gzip: true,
        drop_oldest: true,
        retries: 2,
    }
}

#[test]
fn sends_headers_gzip_and_version_header() {
    let (endpoint, server) =
        spawn_server(vec![(202, r#"{"batch_id":"b1","accepted":1,"dropped":0}"#)]);
    let sink = LogSink::new(config(endpoint)).expect("sink");
    assert!(sink.send_line("ERROR order failed"));
    sink.flush();
    let stats = sink.shutdown();
    assert_eq!(stats.sent, 1, "{stats:?}");
    assert_eq!(stats.errors, 0, "{stats:?}");

    let captured = server.join().expect("fake server");
    assert_eq!(captured.len(), 1);
    let request = &captured[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/v1/logs/ingest");
    assert_eq!(
        request.headers.get("x-api-key").map(String::as_str),
        Some("secret-key")
    );
    assert_eq!(
        request.headers.get("x-ibis-project").map(String::as_str),
        Some("acme/api")
    );
    assert_eq!(
        request.headers.get("x-ibis-source").map(String::as_str),
        Some("orders.log")
    );
    assert!(request.headers.contains_key("idempotency-key"));
    assert_eq!(
        request.headers.get("content-encoding").map(String::as_str),
        Some("gzip")
    );
    let mut decoder = GzDecoder::new(request.body.as_slice());
    let mut body = String::new();
    decoder.read_to_string(&mut body).expect("gzip body");
    assert!(body.contains("version=1.2.3"), "{body}");
    assert!(body.contains("ERROR order failed"), "{body}");
}

#[test]
fn retries_reuse_the_idempotency_key() {
    let (endpoint, server) = spawn_server(vec![
        (500, "try again"),
        (202, r#"{"batch_id":"b1","accepted":1,"dropped":0}"#),
    ]);
    let sink = LogSink::new(LogSinkConfig {
        gzip: false,
        ..config(endpoint)
    })
    .expect("sink");
    assert!(sink.send_line("WARN retry me"));
    // One retry backoff is 250 ms; 800 ms covers it comfortably.
    thread::sleep(Duration::from_millis(800));
    let stats = sink.shutdown();
    assert_eq!(stats.batches, 1, "{stats:?}");
    assert_eq!(stats.errors, 0, "{stats:?}");

    let captured = server.join().expect("fake server");
    assert_eq!(captured.len(), 2, "{captured:?}");
    let first = captured[0]
        .headers
        .get("idempotency-key")
        .expect("first key");
    let second = captured[1]
        .headers
        .get("idempotency-key")
        .expect("second key");
    assert_eq!(first, second);
}

#[test]
fn permanent_4xx_is_not_retried() {
    let (endpoint, server) = spawn_server(vec![(400, "bad request")]);
    let sink = LogSink::new(LogSinkConfig {
        gzip: false,
        ..config(endpoint)
    })
    .expect("sink");
    assert!(sink.send_line("INFO bad"));
    let stats = sink.shutdown();
    assert_eq!(stats.errors, 1, "{stats:?}");
    assert_eq!(stats.dropped, 1, "{stats:?}");
    let captured = server.join().expect("fake server");
    assert_eq!(captured.len(), 1, "{captured:?}");
}
