# Log ingestion and version-aware analysis (WQ-11)

**Status:** implemented, opt-in (0.3.0). The legacy synchronous upload stays
the default.
**Spec:** [2026-11-17-wq11-log-ingestion-version-aware-spec.md](planning/2026-11-17-wq11-log-ingestion-version-aware-spec.md).
**Pipeline:** [log_analysis_pipeline.md](log_analysis_pipeline.md).
**Settings reference:** [ai_and_settings.md](ai_and_settings.md#log-ingestion-wq-11).

Ibis **analyzes logs, it does not collect them**. The raw lines stay in the
file (or in the producer's spool); the knowledge graph stores the source
identity, the version evidence, the anomaly markers and the review state. No
raw log is written to the graph.

## 1. Channels

| Channel | Mode | Durable before 202 | Use |
|---|---|---|---|
| `POST /api/v1/logs/upload` | legacy sync | n/a (analysis inline) | existing producers; unchanged |
| `POST /api/v1/logs/ingest` | async | yes (spool `.ready` when `spool.mode=spool`) | batch/NDJSON producers |
| `POST /api/v1/logs/stream` | async chunked | same as ingest | long-lived streams |
| `logs_root` watcher | always | file on disk | app logs, file-first |
| `logs_root/_ingest` | file-first | spool/file | the async path's landing zone |
| `ibis logs ship` / `ibis-log-sink` | async producer | endpoint 202 | Rust/CLI/any stack |

The async endpoints are mounted only when
`log_ingestion.http.mode=async`; `sync` keeps the legacy path exactly as
before. `GET /` advertises `/api/v1/logs/ingest` and `/stream` only in async
mode.

## 2. File-first and the spool

```
producer -> POST /api/v1/logs/ingest
         -> (spool.mode=spool) <logs_root>/_spool/<project>/<source>/*.ready
         -> drainer appends to <logs_root>/_ingest/<project>/<source>/<date>.log
         -> watcher/tailer analyzes the file once
```

- `spool.mode=direct` (default): the endpoint enqueues the batch in memory and
  the analyzer runs in the background; the 202 is an acceptance, not a
  durability guarantee.
- `spool.mode=spool`: the batch is fsynced and renamed `.ready` **before** the
  202; the drainer appends it to `_ingest` and marks `.done`. A crash replays
  `.ready` at boot; a quota/IO error answers 503 with `Retry-After`.
- The watcher owns one tailer per file; the offset is persisted in
  `log_file.offset` and advances only after a successful analysis. A lost
  `notify` event costs latency, not lines (30 s reconciliation walk).
- **One writer per `logs_root`.** The spool drainer and the watcher are
  single-writer; do not point two runtimes at the same `logs_root`. A shared
  DB is fine; a shared file tree is not a supported topology.

## 3. Identity

```
log_source = (project_key, source_id, version_ref)
log_file   = (log_source, file_name)
```

- `project_key` comes from the endpoint's `X-Ibis-Project` / query `project`,
  a scoped `http.keys[]` entry, or the analyzer's path inference.
- `_ingest` sources use the source directory (`_ingest/<project>/<source>/`);
  app-owned logs use the file stem.
- A known `version_ref` is part of the `log_file` id, so a new source-version
  does not rewrite the previous file record.
- Legacy basename rows are preserved; their offset is adopted only when the
  row still points at the same path.

## 4. Version acquisition

With `log_ingestion.version_aware.enabled=true`, the analyzer resolves the
version before the identity, highest confidence first:

| # | Layer | Source | Confidence |
|---|---|---|---|
| 1 | explicit | API/sink/config `version_ref` | 1.00 |
| 2 | build metadata | `GIT_COMMIT`, `GIT_BRANCH`, `APP_VERSION`, `IMAGE_TAG`, `BUILD_ID`, `K_REVISION` | 0.90 |
| 3 | log header | regex over the first 20 lines | 0.80 / 0.70 |
| 4 | naming template | `log_ingestion.naming.templates[]` | 0.60 |
| 5 | data + branch | opt-in `version_aware.data_heuristic` | 0.30 |
| 6 | project baseline | current project commit | 0.20 |
| 7 | AI assist | seam only; T2.5 dropped for v1 | 0.10 |

The sink emits the layer-3 header automatically:

```text
2026-11-29T10:00:00.000Z INFO ibis-log-sink version=1.4.2 commit=4c1d9ab branch=release/1.4 env=prod
```

A version without a resolved commit is `stale` in the review state, not
auto-confirmed.

## 5. Review/monitor

`log_ingestion.review.enabled=true` exposes:

- `GET /api/v1/logs/sources` (filters: `state`, `project`, `limit`);
- `GET /api/v1/logs/sources/{id}` (metadata + files + anomaly counts);
- `POST .../{id}/confirm`, `.../{id}/mute`, `.../{id}/reinfer`,
  `POST /api/v1/logs/sources/confirm` (bulk);
- `ibis logs sources [list|show|confirm|mute|reinfer|bulk-confirm]`;
- Settings -> **Logs**;
- MCP `ibis://logs/sources` and `ibis://logs/sources/{id}` (read-only).

States: `auto` (current + version/commit + confidence >= 0.8), `review`
(everything else), `manual` (human confirmed), `stale` (not the newest version
of the source, or a version without a resolved commit). `muted` is a separate
flag; a muted row keeps its derived state but is excluded from bulk confirm.
The review surface never shows log content.

## 6. HTTP contract (async)

```http
POST /api/v1/logs/ingest
X-API-Key: <legacy api_key or a keys[] entry>
X-Ibis-Project: acme/api
X-Ibis-Source: orders.log
Idempotency-Key: <uuid>
Content-Type: application/x-ndjson
Content-Encoding: gzip        # optional
```

- Body: a JSON array of strings or NDJSON lines.
- `202 {batch_id, accepted, dropped}`: accepted; analysis is asynchronous.
- `400` malformed JSON/gzip; `401` missing/unknown key; `403` disabled or
  `mode=sync`; `409` same idempotency key in flight; `413` body/line/batch
  limit; `429` queue full or rate limit; `503` queue closed/quota.
- `Idempotency-Key` is deduped through `log_ingest_batch` (TTL 24 h by
  default): a replay returns the stored 202 with `replayed=true`; a concurrent
  request gets 409. Only an explicit key is deduped; a generated one is unique.
- Limits: `stream.max_batch` (1000), `stream.max_line` (64 KiB),
  `stream.max_body` (8 MiB, before and after gzip).
- Keys: `http.api_key` (legacy shared) or `http.keys[]` `{key, project,
  rate_limit}`; masked in the Settings API.

## 7. Sink crate and CLI

`crates/ibis-log-sink` is a non-blocking producer:

```rust
use ibis_log_sink::{LogSink, LogSinkConfig};
use tracing_subscriber::layer::SubscriberExt;

let sink = LogSink::new(LogSinkConfig {
    endpoint: "http://127.0.0.1:3032".into(),
    api_key: "change-me".into(),
    project: "acme/api".into(),
    source: "orders.log".into(),
    ..Default::default()
})?;
tracing_subscriber::registry().with(sink.layer()).init();
tracing::info!(order_id = 42, "order accepted");
sink.flush();
```

It provides a `tracing` Layer, a `log` adapter, batching, a bounded
drop-oldest queue, gzip, `Idempotency-Key`, retry/backoff and the automatic
version header. The CLI is the same path for stdin:

```bash
printf 'INFO hello\nERROR boom\n' | ibis logs ship \
  --url http://127.0.0.1:3032 --api-key change-me \
  --project acme/api --source orders.log --version 1.4.2
```

Wire examples for Python, Node, Java, .NET and Go live in
[`examples/log-sink/`](../examples/log-sink/README.md).

## 8. Operations

- **Rollback:** `log_ingestion.http.mode=sync` (legacy upload),
  `spool.mode=direct` (no spool), `version_aware.enabled=false`,
  `review.enabled=false`. The schema fields are additive.
- **Crash/replay:** with `spool.mode=spool` the `.ready` file is durable before
  the 202; boot replay drains it; the watcher resumes from `log_file.offset`.
  A 500-line drill with a kill before the drain replayed the whole file after
  restart (502 lines including the version header, one `log_file` row, no
  duplicates).
- **H6 (forensic):** the raw lines are in the file (`_ingest` or the producer's
  file); the graph has `log_source`/`log_file`/`log_entry` metadata. Replay
  and post-mortem come from the file, not from a raw-log DB. A dedicated
  `LogSink` DB is not justified by the drill (T4.1 deferred).
- **Discovery:** async endpoints appear in `GET /` only when
  `http.mode=async`; the sink is a producer, not an MCP tool.
- **Security:** the API key is the boundary; `X-API-Key` is masked in
  Settings; no raw log is written to the graph; `logs_root` must stay on a
  trusted, single-writer tree.
- **Team server:** see [team_server.md](team_server.md) and
  [shared_topology.md](shared_topology.md) for the external DB/TLS topology.

## 9. Tests

```text
cargo test -p ibis-log-sink                         # 9 unit + 3 HTTP + doctest
cargo test -p ibis-httpserver --test log_sink_integration
cargo test -p ibis-httpserver --lib ingest::tests::gzip
cargo test -p ibis-ingest-logs --lib                # analyzer/version/spool
IBIS_LIVE_REQUIRED=1 cargo test -p ibis-server --test log_sources_live
```

Evidence: [T3.1](planning/2026-11-29-wq11-t31-evidence.md),
[T3.2](planning/2026-11-29-wq11-t32-evidence.md),
[T2.4](planning/2026-11-28-wq11-t24-evidence.md).
