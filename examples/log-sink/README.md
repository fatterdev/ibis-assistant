# Log sink examples (WQ-11 T3.1)

The sink is a **producer**: it ships NDJSON to the Ibis async ingest endpoint.
It does not store logs and it does not read the graph. The endpoint must be
mounted with:

```jsonc
"log_ingestion": {
  "http": { "enabled": true, "mode": "async", "api_key": "change-me" }
}
```

## Wire contract

```http
POST /api/v1/logs/ingest
X-API-Key: change-me
X-Ibis-Project: acme/api
X-Ibis-Source: orders.log
Idempotency-Key: 7f4c2d8e-...
Content-Type: application/x-ndjson
Content-Encoding: gzip        # optional

{"timestamp":"...","level":"INFO","message":"order accepted"}
{"timestamp":"...","level":"ERROR","message":"payment failed"}
```

- `202 {batch_id, accepted, dropped}` = accepted (analysis is asynchronous).
- `409` = the same `Idempotency-Key` is still in flight; retry shortly.
- `429` / `5xx` = retry with the **same** key; honour `Retry-After`.
- `4xx` other = do not retry; fix the request.
- One batch is bounded by `log_ingestion.stream.max_batch` (default 1000);
  the body by `stream.max_body` (8 MiB).

The producer may prepend the synthetic version header the analyzer reads:

```text
2026-11-29T10:00:00.000Z INFO ibis-log-sink version=1.4.2 commit=4c1d9ab branch=release/1.4 env=prod
```

It is optional; without it the deterministic acquisition falls back to build
metadata/header/naming/baseline.

## Runnable examples

- [python/ship.py](python/ship.py) - stdin, batching, gzip, retry.
- [node/ship.mjs](node/ship.mjs) - same, using the built-in `fetch`.

```bash
# Python (no third-party dependencies)
printf 'INFO hello\nERROR boom\n' | python examples/log-sink/python/ship.py \
  --url http://127.0.0.1:3032 --api-key change-me \
  --project acme/api --source orders.log

# Node 18+
printf 'INFO hello\nERROR boom\n' | node examples/log-sink/node/ship.mjs \
  --url http://127.0.0.1:3032 --api-key change-me \
  --project acme/api --source orders.log
```

## Other stacks (snippets)

### Java 11+

```java
var client = java.net.http.HttpClient.newHttpClient();
var body = "INFO hello\nERROR boom\n";
var request = java.net.http.HttpRequest.newBuilder()
    .uri(java.net.URI.create(base + "/api/v1/logs/ingest"))
    .header("X-API-Key", key)
    .header("X-Ibis-Project", "acme/api")
    .header("X-Ibis-Source", "orders.log")
    .header("Idempotency-Key", java.util.UUID.randomUUID().toString())
    .header("Content-Type", "application/x-ndjson")
    .POST(java.net.http.HttpRequest.BodyPublishers.ofString(body))
    .build();
var response = client.send(request, java.net.http.HttpResponse.BodyHandlers.ofString());
if (response.statusCode() != 202) throw new RuntimeException(response.body());
```

### .NET 6+

```csharp
using var client = new HttpClient();
using var request = new HttpRequestMessage(HttpMethod.Post, baseUrl + "/api/v1/logs/ingest");
request.Headers.Add("X-API-Key", key);
request.Headers.Add("X-Ibis-Project", "acme/api");
request.Headers.Add("X-Ibis-Source", "orders.log");
request.Headers.Add("Idempotency-Key", Guid.NewGuid().ToString());
request.Content = new StringContent("INFO hello\nERROR boom\n", Encoding.UTF8, "application/x-ndjson");
var response = await client.SendAsync(request);
if ((int)response.StatusCode != 202) throw new Exception(await response.Content.ReadAsStringAsync());
```

### Go 1.21+

```go
body := strings.NewReader("INFO hello\nERROR boom\n")
req, _ := http.NewRequest("POST", base+"/api/v1/logs/ingest", body)
req.Header.Set("X-API-Key", key)
req.Header.Set("X-Ibis-Project", "acme/api")
req.Header.Set("X-Ibis-Source", "orders.log")
req.Header.Set("Idempotency-Key", uuid.NewString())
req.Header.Set("Content-Type", "application/x-ndjson")
resp, err := http.DefaultClient.Do(req)
if err != nil { log.Fatal(err) }
defer resp.Body.Close()
if resp.StatusCode != http.StatusAccepted { log.Fatalf("status %d", resp.StatusCode) }
```

## Rust

Use `crates/ibis-log-sink`:

```rust
let sink = ibis_log_sink::LogSink::new(ibis_log_sink::LogSinkConfig {
    endpoint: "http://127.0.0.1:3032".into(),
    api_key: "change-me".into(),
    project: "acme/api".into(),
    source: "orders.log".into(),
    ..Default::default()
})?;
tracing_subscriber::registry().with(sink.layer()).init();
tracing::info!("order accepted");
sink.flush();
```

## H5 note

The wire examples are the integration surface. A real third-party project is
still needed to measure H5 end-to-end; until then the crate + CLI + examples
are the delivered partial.
