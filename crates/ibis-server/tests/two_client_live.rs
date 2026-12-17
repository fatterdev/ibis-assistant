//! WQ-10 T0.1 — multi-writer audit: two real `SurrealDbExecutor` clients on
//! one shared SurrealDB 4.0.0 instance, plus the E16 lease/fencing (H2) probe.
//!
//! Live test: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root), one scratch database per test, removed at the end. With
//! `IBIS_LIVE_REQUIRED=1` an unreachable server FAILS instead of skipping
//! (same contract as `crates/ibis-db/tests/live_surreal.rs`).
//!
//! Run (the conflict counter is process-global, so serialize the tests):
//! ```text
//! cargo test -p ibis-server --test two_client_live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! This file is test-only: no production code, schema or config is changed.
//! Measured numbers are recorded in `docs/planning/2026-11-17-wq10-evidence.md`.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tracing_subscriber::layer::SubscriberExt;

use ibis_ai::{AIProvider, AiError};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::ids::record_id_to_plain;
use ibis_db::schema;
use ibis_ingest_code::{ingest_codebase, CodeAIClient};
use ibis_optimization::tasks::{
    PassCheckpoint, TaskCheckpoint, TaskParams, TaskPolicy, TaskStatus,
};
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::MemorySearchParams;
use ibis_search::{ActorContext, SearchService};
use ibis_server::tasks::{
    CreateOutcome, DbTaskStore, NewTask, TaskEvents, TaskPass, TaskRunOutcome, TaskRunner,
    TaskStore,
};
use tokio_util::sync::CancellationToken;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_wq10";
/// HNSW dimension of the `memory.embedding` index (schema default).
const EMBED_DIM: usize = 768;
/// Writer iterations for the H1 workload (the T0.1 envelope is 200–500).
const WRITE_ITERATIONS: usize = 500;
/// Projects the writer cycles through. The first one is also the project the
/// second client ingests and writes to, so both clients contend on the same
/// `repo` record — the real shared write target of `memory_add`.
// WQ-13 B6: the projects are assigned repo record ids (the test writes the
// memory rows directly; a display name is not an identity).
const PROJECTS: [&str; 3] = [
    "repo:⟨wq10_shared⟩",
    "repo:⟨wq10_alpha⟩",
    "repo:⟨wq10_beta⟩",
];

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}
const SHARED_PROJECT: &str = PROJECTS[0];

// ---------------------------------------------------------------------------
// Live server plumbing
// ---------------------------------------------------------------------------

fn live_url() -> String {
    std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string())
}

fn live_required() -> bool {
    std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1")
}

/// Connects to the shared dev server and selects a fresh scratch database.
/// Returns `None` when the server is unreachable (test skips) unless
/// `IBIS_LIVE_REQUIRED=1`, which turns the skip into a hard failure.
async fn connect_scratch(prefix: &str) -> Option<(SurrealDbExecutor, String)> {
    let db_name = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
    match SurrealDbExecutor::connect(&live_url(), NS, &db_name, "root", "root").await {
        Ok(exec) => Some((exec, db_name)),
        Err(err) => {
            if live_required() {
                panic!("IBIS_LIVE_REQUIRED=1 but SurrealDB is unreachable: {err}");
            }
            eprintln!("[WQ10] live: SurrealDB not reachable ({err}), skipping");
            None
        }
    }
}

/// A second, independent connection to the same scratch database.
async fn connect_same(db_name: &str) -> SurrealDbExecutor {
    SurrealDbExecutor::connect(&live_url(), NS, db_name, "root", "root")
        .await
        .expect("second client connection")
}

async fn cleanup(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

/// `surreal` binary for the embedded baseline: `IBIS_SURREAL_BIN` first, then
/// the first `surreal(.exe)` on `PATH`.
fn find_surreal_bin() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("IBIS_SURREAL_BIN") {
        let path = PathBuf::from(raw);
        if path.is_file() {
            return Some(path);
        }
    }
    let exe = if cfg!(windows) {
        "surreal.exe"
    } else {
        "surreal"
    };
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    let port = probe.local_addr().expect("probe addr").port();
    drop(probe);
    port
}

// ---------------------------------------------------------------------------
// Deterministic AI / ingest stubs (no network)
// ---------------------------------------------------------------------------

/// Deterministic, normalized 768-dim embedding derived from the text bytes.
/// No network, no clock, no RNG: two runs of the same input produce the same
/// vector, so the harness is reproducible.
struct DeterministicAi;

impl DeterministicAi {
    fn vector(text: &str) -> Vec<f32> {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in text.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        let mut state = hash | 1;
        let mut vector = Vec::with_capacity(EMBED_DIM);
        for _ in 0..EMBED_DIM {
            // xorshift64: deterministic, no external RNG.
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let unit = ((state >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0;
            vector.push(unit as f32);
        }
        let norm = vector
            .iter()
            .map(|value| f64::from(*value) * f64::from(*value))
            .sum::<f64>()
            .sqrt();
        if norm > 0.0 {
            for value in &mut vector {
                *value = (f64::from(*value) / norm) as f32;
            }
        }
        vector
    }

    fn f64_vector(text: &str) -> Vec<f64> {
        Self::vector(text)
            .into_iter()
            .map(f64::from)
            .collect::<Vec<f64>>()
    }
}

#[async_trait]
impl AIProvider for DeterministicAi {
    fn name(&self) -> &str {
        "wq10-deterministic"
    }

    async fn is_functional(&self) -> bool {
        true
    }

    async fn embed_text(&self, text: &str) -> Result<Vec<f32>, AiError> {
        Ok(Self::vector(text))
    }

    async fn batch_embed_text(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, AiError> {
        Ok(texts.iter().map(|text| Self::vector(text)).collect())
    }
}

/// Code-ingest only needs the sync embedding probe; `None` disables sparse-AST
/// rule synthesis. Chunks are persisted with `batch_status = 'pending'`, so
/// the ingest lane never calls an embedding provider itself.
struct IngestAi;

#[async_trait]
impl CodeAIClient for IngestAi {
    fn is_embedding_functional(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// Metrics
// ---------------------------------------------------------------------------

#[derive(Default)]
struct OpMetrics {
    ops: usize,
    errors: usize,
    latencies: Vec<Duration>,
}

impl OpMetrics {
    fn record(&mut self, elapsed: Duration, ok: bool) {
        self.ops += 1;
        if !ok {
            self.errors += 1;
        }
        self.latencies.push(elapsed);
    }

    /// Nearest-rank p95.
    fn p95(&self) -> Duration {
        if self.latencies.is_empty() {
            return Duration::ZERO;
        }
        let mut sorted = self.latencies.clone();
        sorted.sort_unstable();
        let rank = ((sorted.len() as f64) * 0.95).ceil() as usize;
        sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
    }

    fn p95_ms(&self) -> f64 {
        self.p95().as_secs_f64() * 1000.0
    }

    fn error_rate(&self) -> f64 {
        if self.ops == 0 {
            0.0
        } else {
            self.errors as f64 / self.ops as f64
        }
    }
}

/// Process-global counter fed by a tracing layer: the executor logs
/// `SQL Transaction Conflict. Retrying (n/3)...` on every retried attempt, and
/// those retries are invisible to the caller, so this is the only place the
/// harness can observe them without touching production code.
static CONFLICT_COUNTER: OnceLock<(Arc<AtomicUsize>, bool)> = OnceLock::new();

struct ConflictLayer(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ConflictLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct Visitor {
            hit: bool,
        }
        impl tracing::field::Visit for Visitor {
            fn record_debug(
                &mut self,
                _field: &tracing::field::Field,
                value: &dyn std::fmt::Debug,
            ) {
                if format!("{value:?}").contains("Transaction Conflict") {
                    self.hit = true;
                }
            }
        }
        let mut visitor = Visitor { hit: false };
        event.record(&mut visitor);
        if visitor.hit {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn conflict_counter() -> Arc<AtomicUsize> {
    let (counter, installed) = CONFLICT_COUNTER.get_or_init(|| {
        let counter = Arc::new(AtomicUsize::new(0));
        let installed = tracing::subscriber::set_global_default(
            tracing_subscriber::registry().with(ConflictLayer(counter.clone())),
        )
        .is_ok();
        (counter, installed)
    });
    if !*installed {
        eprintln!("[WQ10] conflict counter: a global tracing subscriber was already set");
    }
    counter.clone()
}

// ---------------------------------------------------------------------------
// H1 workload
// ---------------------------------------------------------------------------

fn memory_params(index: usize, project: &str) -> AddMemoryParams {
    // Valid `memory_kind` values from the schema union (design.rs DDL). All
    // four are Surreal-owned: `decision`/`rule`/`fix` would go through the
    // git claim store, which this DB-only harness does not configure.
    const KINDS: [&str; 4] = ["fact", "observation", "reasoning", "design"];
    AddMemoryParams {
        project_name: project.to_string(),
        kind: KINDS[index % KINDS.len()].to_string(),
        title: format!("wq10 memory {index}"),
        content: format!(
            "WQ-10 two-client harness deterministic memory #{index} for {project}: \
             lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod \
             tempor incididunt ut labore et dolore magna aliqua"
        ),
        status: "current".to_string(),
        confidence: Some(0.5 + (index % 5) as f64 / 10.0),
        visibility: "team".to_string(),
        owner: "wq10-harness".to_string(),
        actor: "wq10-harness".to_string(),
        tags: vec!["wq10".to_string(), format!("bucket-{}", index % 7)],
        // Precomputed: the write path never needs the AI provider, but the
        // service is constructed with one (search_memory/ask_project do).
        embedding: DeterministicAi::f64_vector(&format!("wq10-embedding-{index}-{project}")),
        provenance_tool: "wq10_two_client_harness".to_string(),
        provenance_session: format!("wq10-run-{index}"),
        ..Default::default()
    }
}

struct WriterReport {
    metrics: OpMetrics,
    ids: Vec<String>,
    /// Failures keyed by project — the shared project is the contention point.
    failures_by_project: std::collections::BTreeMap<String, usize>,
}

struct SoakReport {
    client: usize,
    writes: WriterReport,
    searches: OpMetrics,
}

/// One soak client: `memory_add` on the shared projects plus a periodic
/// `search_memory` read. The 50 ms pause keeps the run bounded (~20 writes/s
/// per client) while still exercising the shared repo record.
async fn run_soak_client(
    service: SearchService,
    stop: Arc<AtomicBool>,
    client: usize,
) -> SoakReport {
    let mut writes = WriterReport {
        metrics: OpMetrics::default(),
        ids: Vec::new(),
        failures_by_project: std::collections::BTreeMap::new(),
    };
    let mut searches = OpMetrics::default();
    let mut index = client * 1_000_000;

    while !stop.load(Ordering::Relaxed) {
        let project = PROJECTS[index % PROJECTS.len()];
        let mut params = memory_params(index, project);
        let started = Instant::now();
        match service.add_memory(&ActorContext::LOCAL, &mut params).await {
            Ok(id) => {
                writes.metrics.record(started.elapsed(), true);
                writes.ids.push(id);
            }
            Err(err) => {
                writes.metrics.record(started.elapsed(), false);
                *writes
                    .failures_by_project
                    .entry(project.to_string())
                    .or_insert(0) += 1;
                eprintln!("[WQ10] soak client {client} memory_add failed: {err}");
            }
        }
        index += 1;

        if index.is_multiple_of(10) {
            let started = Instant::now();
            let search = service
                .search_memory(
                    &ActorContext::LOCAL,
                    MemorySearchParams {
                        project_name: project.to_string(),
                        query: "wq10 soak deterministic harness memory".to_string(),
                        limit: 10,
                        ..Default::default()
                    },
                )
                .await;
            searches.record(started.elapsed(), search.is_ok());
            if let Err(err) = search {
                eprintln!("[WQ10] soak client {client} search_memory failed: {err}");
            }
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    SoakReport {
        client,
        writes,
        searches,
    }
}

/// The client-A workload, shared verbatim by the two-client run and both
/// single-client baselines so the p95 comparison is apples to apples.
async fn run_writer(service: &SearchService, projects: &[&str], iterations: usize) -> WriterReport {
    let mut metrics = OpMetrics::default();
    let mut ids = Vec::with_capacity(iterations);
    let mut failures_by_project = std::collections::BTreeMap::new();
    for index in 0..iterations {
        let project = projects[index % projects.len()];
        let mut params = memory_params(index, project);
        let started = Instant::now();
        match service.add_memory(&ActorContext::LOCAL, &mut params).await {
            Ok(id) => {
                metrics.record(started.elapsed(), true);
                ids.push(id);
            }
            Err(err) => {
                metrics.record(started.elapsed(), false);
                *failures_by_project.entry(project.to_string()).or_insert(0) += 1;
                eprintln!("[WQ10] memory_add #{index} ({project}) failed: {err}");
            }
        }
    }
    WriterReport {
        metrics,
        ids,
        failures_by_project,
    }
}

struct ClientBReport {
    ingest: OpMetrics,
    ask: OpMetrics,
    search: OpMetrics,
    writes: WriterReport,
    ingest_ok: bool,
    ingest_error: Option<String>,
}

fn write_fixture_repo(root: &Path) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).expect("fixture src dir");
    for file in 0..8 {
        let mut body = String::new();
        for func in 0..3 {
            body.push_str(&format!(
                "pub fn handler_{file}_{func}(input: &str) -> String {{\n    \
                 let value = input.trim();\n    \
                 format!(\"file {file} fn {func}: {{value}}\")\n}}\n\n"
            ));
        }
        std::fs::write(src.join(format!("module_{file}.rs")), body).expect("fixture file");
    }
    std::fs::write(
        root.join("README.md"),
        "# WQ-10 two-client fixture\n\nDeterministic fixture repository for the code-ingest lane.\n",
    )
    .expect("fixture readme");
}

/// Client B: ingest a small temp repo once, then keep reading (ask_project +
/// search_memory) and writing one memory per iteration on the project client A
/// also writes. The shared `repo` record is the contention point.
async fn run_client_b(service: SearchService, stop: Arc<AtomicBool>) -> ClientBReport {
    let mut ingest_metrics = OpMetrics::default();
    let mut ask_metrics = OpMetrics::default();
    let mut search_metrics = OpMetrics::default();
    let mut writes = WriterReport {
        metrics: OpMetrics::default(),
        ids: Vec::new(),
        failures_by_project: std::collections::BTreeMap::new(),
    };

    let fixture = tempfile::tempdir().expect("client B fixture tempdir");
    write_fixture_repo(fixture.path());
    let mut supported = ibis_core::config::Config::default().supported_extensions;
    supported.push(".rs".to_string());
    supported.push(".md".to_string());
    let cfg = ibis_core::config::Config {
        code_concurrency: 2,
        supported_extensions: supported,
        ..Default::default()
    };

    let db = service.db.clone().expect("client B executor");
    let started = Instant::now();
    let ingest = ingest_codebase(
        db,
        Arc::new(IngestAi),
        fixture.path().to_str().expect("utf8 fixture path"),
        SHARED_PROJECT,
        SHARED_PROJECT,
        Some(&cfg),
        None,
    )
    .await;
    let ingest_ok = ingest.is_ok();
    let ingest_error = ingest.err().map(|err| err.to_string());
    ingest_metrics.record(started.elapsed(), ingest_ok);
    if let Some(err) = &ingest_error {
        eprintln!("[WQ10] client B ingest failed: {err}");
    }

    let mut iteration = 0usize;
    while !stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        let ask = service
            .ask_project(&ActorContext::LOCAL, "wq10 deterministic harness memory")
            .await;
        ask_metrics.record(started.elapsed(), ask.is_ok());
        if let Err(err) = ask {
            eprintln!("[WQ10] client B ask_project failed: {err}");
        }

        let started = Instant::now();
        let search = service
            .search_memory(
                &ActorContext::LOCAL,
                MemorySearchParams {
                    project_name: SHARED_PROJECT.to_string(),
                    query: "wq10 deterministic harness memory".to_string(),
                    limit: 10,
                    ..Default::default()
                },
            )
            .await;
        search_metrics.record(started.elapsed(), search.is_ok());
        if let Err(err) = search {
            eprintln!("[WQ10] client B search_memory failed: {err}");
        }

        let mut params = memory_params(1_000_000 + iteration, SHARED_PROJECT);
        let started = Instant::now();
        match service.add_memory(&ActorContext::LOCAL, &mut params).await {
            Ok(id) => {
                writes.metrics.record(started.elapsed(), true);
                writes.ids.push(id);
            }
            Err(err) => {
                writes.metrics.record(started.elapsed(), false);
                *writes
                    .failures_by_project
                    .entry(SHARED_PROJECT.to_string())
                    .or_insert(0) += 1;
                eprintln!("[WQ10] client B memory_add failed: {err}");
            }
        }

        iteration += 1;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    ClientBReport {
        ingest: ingest_metrics,
        ask: ask_metrics,
        search: search_metrics,
        writes,
        ingest_ok,
        ingest_error,
    }
}

/// One client in the shared-record probe: `iterations` UPSERTs of the *same*
/// record, with an explicit 3-retry loop that mirrors the executor's documented
/// policy (backoff 100/200/300 ms). The executor's own retry predicate is what
/// this probe isolates: the loop here retries on any error, the executor only
/// on the literal `transaction conflict` token.
struct ProbeReport {
    attempts: usize,
    first_attempt_failures: usize,
    retried_successes: usize,
    final_failures: usize,
}

async fn probe_shared_record(
    exec: Arc<dyn Executor>,
    record: &str,
    iterations: usize,
) -> ProbeReport {
    let mut report = ProbeReport {
        attempts: 0,
        first_attempt_failures: 0,
        retried_successes: 0,
        final_failures: 0,
    };
    for _ in 0..iterations {
        let mut succeeded = false;
        for attempt in 0..3u64 {
            report.attempts += 1;
            let sql = format!("UPSERT {record} SET label = $label;");
            let name = if attempt % 2 == 0 {
                "wq10-probe-a"
            } else {
                "wq10-probe-b"
            };
            let vars = ibis_db::executor::vars([("label", ibis_db::value::Value::from_t(name))]);
            match exec.smart_query(&sql, vars).await {
                Ok(_) => {
                    if attempt > 0 {
                        report.retried_successes += 1;
                    }
                    succeeded = true;
                    break;
                }
                Err(err) => {
                    if attempt == 0 {
                        report.first_attempt_failures += 1;
                    }
                    if attempt == 2 {
                        eprintln!("[WQ10] probe: final failure: {err}");
                    }
                    tokio::time::sleep(Duration::from_millis(100 * (attempt + 1))).await;
                }
            }
        }
        if !succeeded {
            report.final_failures += 1;
        }
    }
    report
}

/// Same shape as the pre-B6 `add_memory` transaction (repo upsert + memory
/// create), where the repo row is the shared write target. Both use an explicit
/// 3-retry loop that mirrors the executor's documented policy, so the probe
/// also answers whether a working retry predicate would have recovered the
/// conflicts.
async fn probe_shared_relate(
    exec: Arc<dyn Executor>,
    repo: &str,
    iterations: usize,
) -> ProbeReport {
    let mut report = ProbeReport {
        attempts: 0,
        first_attempt_failures: 0,
        retried_successes: 0,
        final_failures: 0,
    };
    for _ in 0..iterations {
        let memory_key = format!("probe_{}", uuid::Uuid::new_v4().simple());
        let memory = format!("memory:\u{27e8}{memory_key}\u{27e9}");
        let mut succeeded = false;
        for attempt in 0..3u64 {
            report.attempts += 1;
            let sql = format!(
                "BEGIN TRANSACTION; UPSERT {repo} SET label = $label; \
                 LET $mem = CREATE {memory} SET content = $content, project = {repo}; \
                 COMMIT TRANSACTION;"
            );
            let name = if attempt % 2 == 0 {
                "wq10-probe-a"
            } else {
                "wq10-probe-b"
            };
            let vars = ibis_db::executor::vars([
                ("label", ibis_db::value::Value::from_t(name)),
                (
                    "content",
                    ibis_db::value::Value::from_t(format!("probe {memory_key}")),
                ),
            ]);
            match exec.smart_query(&sql, vars).await {
                Ok(_) => {
                    if attempt > 0 {
                        report.retried_successes += 1;
                    }
                    succeeded = true;
                    break;
                }
                Err(err) => {
                    if attempt == 0 {
                        report.first_attempt_failures += 1;
                    }
                    if attempt == 2 {
                        eprintln!("[WQ10] relate probe: final failure: {err}");
                    }
                    tokio::time::sleep(Duration::from_millis(100 * (attempt + 1))).await;
                }
            }
        }
        if !succeeded {
            report.final_failures += 1;
        }
    }
    report
}

/// Expected-vs-stored reconciliation: every successful `memory_add` id must
/// exist, and the table must not contain rows the harness did not expect.
async fn reconcile_memory(exec: &dyn Executor, expected: &[String]) -> (usize, usize, usize) {
    let stored = exec
        .select_value_ids("SELECT VALUE id FROM memory;")
        .await
        .expect("select memory ids");
    let stored_set: HashSet<&str> = stored.iter().map(String::as_str).collect();
    let missing = expected
        .iter()
        .filter(|id| !stored_set.contains(id.as_str()))
        .count();
    let unique_expected: HashSet<&str> = expected.iter().map(String::as_str).collect();
    let duplicates = expected.len().saturating_sub(unique_expected.len());
    (stored.len(), missing, duplicates)
}

#[tokio::test]
#[ignore = "live SurrealDB 4.0.0 required (IBIS_LIVE_REQUIRED=1)"]
async fn h1_two_client_external() {
    let Some((exec_a, db_name)) = connect_scratch("wq10_h1").await else {
        return;
    };
    let exec_a: Arc<dyn Executor> = Arc::new(exec_a);
    let exec_b: Arc<dyn Executor> = Arc::new(connect_same(&db_name).await);
    schema::init_schema(exec_a.as_ref())
        .await
        .expect("init schema once");

    let conflicts = conflict_counter();
    conflicts.store(0, Ordering::SeqCst);

    let ai = Arc::new(DeterministicAi);
    let service_a = SearchService::new(Some(exec_a.clone()), Some(ai.clone()));
    let service_b = SearchService::new(Some(exec_b.clone()), Some(ai));

    let stop = Arc::new(AtomicBool::new(false));
    let client_b = tokio::spawn(run_client_b(service_b, stop.clone()));

    let writer = run_writer(&service_a, &PROJECTS, WRITE_ITERATIONS).await;

    stop.store(true, Ordering::SeqCst);
    let reader = client_b.await.expect("client B task");
    let conflict_retries = conflicts.load(Ordering::SeqCst);

    let mut expected = writer.ids.clone();
    expected.extend(reader.writes.ids.iter().cloned());
    let (stored, missing, duplicates) = reconcile_memory(exec_a.as_ref(), &expected).await;

    println!(
        "[WQ10] H1 two-client: a_ops={} a_errors={} a_p95_ms={:.2} a_fail_by_project={:?} | \
         b_ingest_ops={} b_ingest_errors={} b_ingest_p95_ms={:.2} | \
         b_ask_ops={} b_ask_errors={} b_ask_p95_ms={:.2} | \
         b_search_ops={} b_search_errors={} b_search_p95_ms={:.2} | \
         b_write_ops={} b_write_errors={} b_write_p95_ms={:.2} b_write_fail_by_project={:?} | \
         conflict_retries={} | expected_rows={} stored_rows={} missing={} duplicates={}",
        writer.metrics.ops,
        writer.metrics.errors,
        writer.metrics.p95_ms(),
        writer.failures_by_project,
        reader.ingest.ops,
        reader.ingest.errors,
        reader.ingest.p95_ms(),
        reader.ask.ops,
        reader.ask.errors,
        reader.ask.p95_ms(),
        reader.search.ops,
        reader.search.errors,
        reader.search.p95_ms(),
        reader.writes.metrics.ops,
        reader.writes.metrics.errors,
        reader.writes.metrics.p95_ms(),
        reader.writes.failures_by_project,
        conflict_retries,
        expected.len(),
        stored,
        missing,
        duplicates,
    );

    assert!(
        reader.ingest_ok,
        "client B ingest failed: {:?}",
        reader.ingest_error
    );
    assert_eq!(missing, 0, "every acknowledged memory_add must be stored");
    assert_eq!(duplicates, 0, "record ids must be unique");
    assert_eq!(
        stored,
        expected.len(),
        "the DB must contain exactly the acknowledged memory rows (no extras)"
    );

    // The 1% threshold is the falsification criterion (WQ-10 spec §2.1), not a
    // harness failure: a breach is the RESULT of this experiment. Keep the run
    // reproducible (green test) and print the verdict; the evidence doc and
    // the spec register carry the consequence.
    let a_rate = writer.metrics.error_rate();
    let b_rate = reader.writes.metrics.error_rate();
    let verdict = if a_rate > 0.01 || b_rate > 0.01 {
        "falsificata"
    } else {
        "sostenuta"
    };
    println!(
        "[WQ10] H1 verdict: {verdict} (a_error_rate={a_rate:.4}, b_write_error_rate={b_rate:.4}, \
         threshold=0.01, a_p95_ms={:.2})",
        writer.metrics.p95_ms()
    );

    cleanup(exec_a.as_ref(), &db_name).await;
}

/// Shared H1 multi-client soak/contention harness. `clients` independent
/// executors write to the shared projects and read periodically; the test
/// reconciles every acknowledged row and prints the H1 verdict.
async fn h1_clients(label: &str, prefix: &str, clients: usize, secs: u64) {
    let Some((exec_a, db_name)) = connect_scratch(prefix).await else {
        return;
    };
    let exec_a: Arc<dyn Executor> = Arc::new(exec_a);
    schema::init_schema(exec_a.as_ref())
        .await
        .expect("init schema once");

    let conflicts = conflict_counter();
    conflicts.store(0, Ordering::SeqCst);

    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    for client in 0..clients {
        let exec: Arc<dyn Executor> = if client == 0 {
            exec_a.clone()
        } else {
            Arc::new(connect_same(&db_name).await)
        };
        let ai = Arc::new(DeterministicAi);
        let service = SearchService::new(Some(exec), Some(ai));
        let stop = stop.clone();
        handles.push(tokio::spawn(async move {
            run_soak_client(service, stop, client).await
        }));
    }

    let started = Instant::now();
    tokio::time::sleep(Duration::from_secs(secs)).await;
    stop.store(true, Ordering::SeqCst);

    let mut reports = Vec::new();
    for handle in handles {
        reports.push(handle.await.expect("soak client"));
    }
    let elapsed = started.elapsed();

    let mut expected = Vec::new();
    let mut writes = 0usize;
    let mut write_errors = 0usize;
    let mut search_ops = 0usize;
    let mut search_errors = 0usize;
    for report in &reports {
        println!(
            "[WQ10] {label} client {}: writes={} write_errors={} search_ops={} search_errors={}",
            report.client,
            report.writes.metrics.ops,
            report.writes.metrics.errors,
            report.searches.ops,
            report.searches.errors,
        );
        expected.extend(report.writes.ids.iter().cloned());
        writes += report.writes.metrics.ops;
        write_errors += report.writes.metrics.errors;
        search_ops += report.searches.ops;
        search_errors += report.searches.errors;
    }

    let (stored, missing, duplicates) = reconcile_memory(exec_a.as_ref(), &expected).await;
    let conflict_retries = conflicts.load(Ordering::SeqCst);
    let write_rate = if writes == 0 {
        0.0
    } else {
        write_errors as f64 / writes as f64
    };
    let search_rate = if search_ops == 0 {
        0.0
    } else {
        search_errors as f64 / search_ops as f64
    };
    println!(
        "[WQ10] {label}: clients={clients} elapsed_s={:.1} writes={writes} write_errors={write_errors} \
         write_error_rate={write_rate:.4} search_ops={search_ops} search_errors={search_errors} \
         search_error_rate={search_rate:.4} conflict_retries={conflict_retries} expected_rows={} \
         stored_rows={stored} missing={missing} duplicates={duplicates}",
        elapsed.as_secs_f64(),
        expected.len()
    );

    assert_eq!(missing, 0, "every acknowledged memory_add must be stored");
    assert_eq!(duplicates, 0, "record ids must be unique");
    assert_eq!(
        stored,
        expected.len(),
        "the DB must contain exactly the acknowledged rows (no extras)"
    );

    // The 1% threshold is the falsification criterion (WQ-10 spec §2.1), not a
    // harness failure: a breach is the RESULT of this experiment.
    let verdict = if write_rate > 0.01 || search_rate > 0.01 {
        "falsificata"
    } else {
        "sostenuta"
    };
    println!("[WQ10] {label} verdict: {verdict} (threshold=0.01)");

    cleanup(exec_a.as_ref(), &db_name).await;
}

#[tokio::test]
#[ignore = "30-minute live soak: WQ10_SOAK_SECS=1800 WQ10_SOAK_CLIENTS=2"]
async fn h1_soak_external() {
    let clients = env_usize("WQ10_SOAK_CLIENTS", 2).clamp(2, 5);
    let secs = env_u64("WQ10_SOAK_SECS", 1800);
    h1_clients("H1 soak", "wq10_soak", clients, secs).await;
}

#[tokio::test]
#[ignore = "3-client live contention: WQ10_THREE_CLIENT_SECS=120"]
async fn h1_three_client_external() {
    let secs = env_u64("WQ10_THREE_CLIENT_SECS", 120);
    h1_clients("H1 three-client", "wq10_three", 3, secs).await;
}

/// Isolates the H1 failure mechanism. Variant 1 upserts the *same* `repo`
/// record from two clients (the plain shared write); variant 2 reproduces the
/// `add_memory` transaction (`UPSERT repo` + `CREATE memory` + `RELATE`), where
/// the edge array on `repo` is the shared write target. Both use an explicit
/// 3-retry loop that mirrors the executor's documented policy, so the probe
/// also answers whether a working retry predicate would have recovered the
/// conflicts.
#[tokio::test]
#[ignore = "live SurrealDB 4.0.0 required (IBIS_LIVE_REQUIRED=1)"]
async fn h1_shared_record_contention_probe() {
    let Some((exec_a, db_name)) = connect_scratch("wq10_probe").await else {
        return;
    };
    let exec_a: Arc<dyn Executor> = Arc::new(exec_a);
    let exec_b: Arc<dyn Executor> = Arc::new(connect_same(&db_name).await);
    schema::init_schema(exec_a.as_ref())
        .await
        .expect("init schema once");

    let conflicts = conflict_counter();
    conflicts.store(0, Ordering::SeqCst);

    let record = "repo:\u{27e8}wq10_probe\u{27e9}";
    let (left, right) = tokio::join!(
        probe_shared_record(exec_a.clone(), record, 200),
        probe_shared_record(exec_b.clone(), record, 200),
    );
    let relate_record = "repo:\u{27e8}wq10_probe_relate\u{27e9}";
    let (relate_left, relate_right) = tokio::join!(
        probe_shared_relate(exec_a.clone(), relate_record, 200),
        probe_shared_relate(exec_b.clone(), relate_record, 200),
    );
    let conflict_retries = conflicts.load(Ordering::SeqCst);

    println!(
        "[WQ10] H1 probe (shared record, 2 clients x 200): a_attempts={} a_first_fail={} a_retried_ok={} a_final_fail={} | \
         b_attempts={} b_first_fail={} b_retried_ok={} b_final_fail={} | executor_conflict_retries={conflict_retries}",
        left.attempts,
        left.first_attempt_failures,
        left.retried_successes,
        left.final_failures,
        right.attempts,
        right.first_attempt_failures,
        right.retried_successes,
        right.final_failures,
    );
    println!(
        "[WQ10] H1 probe (shared repo RELATE, 2 clients x 200): a_attempts={} a_first_fail={} a_retried_ok={} a_final_fail={} | \
         b_attempts={} b_first_fail={} b_retried_ok={} b_final_fail={}",
        relate_left.attempts,
        relate_left.first_attempt_failures,
        relate_left.retried_successes,
        relate_left.final_failures,
        relate_right.attempts,
        relate_right.first_attempt_failures,
        relate_right.retried_successes,
        relate_right.final_failures,
    );

    cleanup(exec_a.as_ref(), &db_name).await;
}

#[tokio::test]
#[ignore = "live SurrealDB 4.0.0 required (IBIS_LIVE_REQUIRED=1)"]
async fn h1_baseline_external_single_client() {
    let Some((exec, db_name)) = connect_scratch("wq10_base").await else {
        return;
    };
    let exec: Arc<dyn Executor> = Arc::new(exec);
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema once");

    let conflicts = conflict_counter();
    conflicts.store(0, Ordering::SeqCst);

    let service = SearchService::new(Some(exec.clone()), Some(Arc::new(DeterministicAi)));
    let writer = run_writer(&service, &PROJECTS, WRITE_ITERATIONS).await;
    let conflict_retries = conflicts.load(Ordering::SeqCst);
    let (stored, missing, duplicates) = reconcile_memory(exec.as_ref(), &writer.ids).await;

    println!(
        "[WQ10] H1 baseline (external, single client): ops={} errors={} p95_ms={:.2} \
         conflict_retries={} expected_rows={} stored_rows={} missing={} duplicates={}",
        writer.metrics.ops,
        writer.metrics.errors,
        writer.metrics.p95_ms(),
        conflict_retries,
        writer.ids.len(),
        stored,
        missing,
        duplicates,
    );

    assert_eq!(missing, 0, "baseline must not lose rows");
    assert_eq!(duplicates, 0);
    assert_eq!(
        stored,
        writer.ids.len(),
        "the baseline DB must contain exactly the acknowledged rows"
    );
    assert!(
        writer.metrics.error_rate() <= 0.01,
        "single-client baseline must stay under 1% errors"
    );

    cleanup(exec.as_ref(), &db_name).await;
}

#[tokio::test]
#[ignore = "live SurrealDB 4.0.0 + a local `surreal` binary required"]
async fn h1_baseline_embedded_single_client() {
    let Some(bin) = find_surreal_bin() else {
        if live_required() {
            panic!("IBIS_LIVE_REQUIRED=1 but no `surreal` binary found for the embedded baseline");
        }
        eprintln!("[WQ10] live: no `surreal` binary found, skipping the embedded baseline");
        return;
    };

    let data_dir = tempfile::tempdir().expect("embedded tempdir");
    let db_file = data_dir.path().join("db");
    let port = free_port();
    let mut manager = ibis_db::process::ProcessManager::start_with_bin(
        &bin,
        "root",
        "root",
        db_file.to_str().expect("utf8 db path"),
        port,
    )
    .await
    .expect("start embedded SurrealDB");

    let exec = SurrealDbExecutor::connect(
        &format!("ws://127.0.0.1:{port}"),
        NS,
        "wq10_baseline_embedded",
        "root",
        "root",
    )
    .await
    .expect("connect embedded");
    let exec: Arc<dyn Executor> = Arc::new(exec);
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema once");

    let service = SearchService::new(Some(exec.clone()), Some(Arc::new(DeterministicAi)));
    let writer = run_writer(&service, &PROJECTS, WRITE_ITERATIONS).await;
    let (stored, missing, duplicates) = reconcile_memory(exec.as_ref(), &writer.ids).await;

    println!(
        "[WQ10] H1 baseline (embedded sidecar, single client): ops={} errors={} p95_ms={:.2} \
         expected_rows={} stored_rows={} missing={} duplicates={}",
        writer.metrics.ops,
        writer.metrics.errors,
        writer.metrics.p95_ms(),
        writer.ids.len(),
        stored,
        missing,
        duplicates,
    );

    assert_eq!(missing, 0, "embedded baseline must not lose rows");
    assert_eq!(duplicates, 0);
    assert_eq!(
        stored,
        writer.ids.len(),
        "the embedded baseline DB must contain exactly the acknowledged rows"
    );
    assert!(
        writer.metrics.error_rate() <= 0.01,
        "embedded single-client baseline must stay under 1% errors"
    );

    manager.stop().await.expect("stop embedded SurrealDB");
}

// ---------------------------------------------------------------------------
// H2 — two workers, lease/fencing and leader kill
// ---------------------------------------------------------------------------

/// Deterministic consolidation-pass stub: records pass starts and the maximum
/// number of concurrently running passes, honours the runner checkpoint, and
/// sleeps briefly per item so the two workers really overlap.
struct CountingPass {
    starts: AtomicUsize,
    active: AtomicUsize,
    max_active: AtomicUsize,
    items: usize,
    item_delay: Duration,
}

impl CountingPass {
    fn new(items: usize, item_delay: Duration) -> Self {
        CountingPass {
            starts: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            items,
            item_delay,
        }
    }
}

impl TaskPass for CountingPass {
    fn run<'a>(
        &'a self,
        _params: &'a TaskParams,
        checkpoint: Option<&'a dyn PassCheckpoint>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            self.starts.fetch_add(1, Ordering::SeqCst);
            let running = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(running, Ordering::SeqCst);
            for index in 0..self.items {
                if let Some(checkpoint) = checkpoint {
                    if !checkpoint.should_continue() {
                        break;
                    }
                    checkpoint.item_done(&format!("item-{index}"), "ok", self.items);
                }
                tokio::time::sleep(self.item_delay).await;
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[derive(Default)]
struct CountingEvents {
    calls: AtomicUsize,
}

impl TaskEvents for CountingEvents {
    fn task_changed(&self, _task_id: &str) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

async fn create_task(store: &DbTaskStore, project: &str) -> String {
    let created = store
        .create_or_get(NewTask::memory_consolidate(project, 20, 10, "wq10").expect("task envelope"))
        .await
        .expect("create task");
    let row = match created {
        CreateOutcome::Created(row) | CreateOutcome::Existing(row) => row,
    };
    record_id_to_plain(&row.id)
}

async fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration, label: &str) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("[WQ10] condition `{label}` not met within {timeout:?}");
}

/// Polls `claim` until the lease expires and a new owner wins. Returns the
/// time elapsed since `since` plus the new epoch.
async fn wait_for_claim(
    store: &DbTaskStore,
    task_id: &str,
    owner: &str,
    policy: &TaskPolicy,
    timeout: Duration,
    since: Instant,
) -> Option<(Duration, i64)> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match store
            .claim(task_id, owner, policy)
            .await
            .expect("claim poll")
        {
            Some(row) => return Some((since.elapsed(), row.lease_epoch)),
            None => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    None
}

#[tokio::test]
#[ignore = "live SurrealDB 4.0.0 required (IBIS_LIVE_REQUIRED=1)"]
async fn h2_two_workers_lease_and_fencing() {
    let Some((exec, db_name)) = connect_scratch("wq10_h2").await else {
        return;
    };
    let exec: Arc<dyn Executor> = Arc::new(exec);
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema once");
    let store = Arc::new(DbTaskStore::new(exec.clone()));
    // Shipped clamp: lease >= 10 s, heartbeat <= lease/2.
    let policy = TaskPolicy::new(10, 1, 3, 30);

    // -- Part 1: two real runners race for the same active task. ------------
    let pass = Arc::new(CountingPass::new(10, Duration::from_millis(20)));
    let events = Arc::new(CountingEvents::default());
    let runner_a = TaskRunner::new(store.clone(), policy, CancellationToken::new());
    let runner_b = TaskRunner::new(store.clone(), policy, CancellationToken::new());
    runner_a.set_events(Some(events.clone()));
    runner_b.set_events(Some(events.clone()));

    let task_a = NewTask::memory_consolidate("wq10-race", 20, 10, "wq10-a").expect("task a");
    let task_b = NewTask::memory_consolidate("wq10-race", 20, 10, "wq10-b").expect("task b");
    let (outcome_a, outcome_b) = tokio::join!(
        runner_a.run_task(task_a, pass.as_ref()),
        runner_b.run_task(task_b, pass.as_ref()),
    );

    let mut completed = 0usize;
    let mut already_running = 0usize;
    for outcome in [&outcome_a, &outcome_b] {
        match outcome {
            Ok(TaskRunOutcome::Completed { .. }) => completed += 1,
            Ok(TaskRunOutcome::AlreadyRunning { .. }) => already_running += 1,
            other => eprintln!("[WQ10] H2 race: unexpected outcome {other:?}"),
        }
    }
    let race_pass_starts = pass.starts.load(Ordering::SeqCst);
    let race_max_concurrent = pass.max_active.load(Ordering::SeqCst);
    let race_notifications = events.calls.load(Ordering::SeqCst);
    println!(
        "[WQ10] H2 race: pass_starts={race_pass_starts} max_concurrent={race_max_concurrent} \
         completed={completed} already_running={already_running} notifications={race_notifications}"
    );
    assert_eq!(race_pass_starts, 1, "one active task → exactly one pass");
    assert_eq!(race_max_concurrent, 1, "passes must never overlap");
    assert_eq!(completed, 1);
    assert_eq!(already_running, 1);

    // -- Part 2: kill the leader mid-pass; the lease must expire and the
    // second worker must take over within `lease_secs`, with no stale write
    // accepted afterwards (fencing).
    let task_id = create_task(&store, "wq10-kill").await;
    let leader = "wq10-leader";
    let claimed = store
        .claim(&task_id, leader, &policy)
        .await
        .expect("leader claim")
        .expect("task is claimable");
    let leader_epoch = claimed.lease_epoch;

    let heartbeats = Arc::new(AtomicUsize::new(0));
    let stop_heartbeat = CancellationToken::new();
    let heartbeat = tokio::spawn({
        let store = store.clone();
        let task_id = task_id.clone();
        let heartbeats = heartbeats.clone();
        let stop = stop_heartbeat.clone();
        async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(policy.heartbeat_secs()));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = ticker.tick() => {
                        match store.heartbeat(&task_id, leader, &policy, leader_epoch).await {
                            Ok(ibis_server::tasks::LeaseCheck::Alive { .. }) => {
                                heartbeats.fetch_add(1, Ordering::SeqCst);
                            }
                            _ => break,
                        }
                    }
                }
            }
        }
    });

    // Two heartbeats prove the leader is alive; then let ~1.5 s of the lease
    // elapse so the takeover measurement is not skewed by polling granularity.
    wait_until(
        || heartbeats.load(Ordering::SeqCst) >= 2,
        Duration::from_secs(5),
        "two leader heartbeats",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;

    let before_kill = store.get(&task_id).await.expect("get").expect("row");
    let expiry = before_kill
        .lease_expires_at
        .expect("lease expiry")
        .into_inner();
    let remaining_at_kill = expiry
        .signed_duration_since(chrono::Utc::now())
        .to_std()
        .unwrap_or_default();
    let killed_at = Instant::now();

    // Kill: no more heartbeats and no more pass writes from the old leader.
    stop_heartbeat.cancel();
    let _ = heartbeat.await;

    let (takeover, new_epoch) = wait_for_claim(
        &store,
        &task_id,
        "wq10-successor",
        &policy,
        Duration::from_secs(20),
        killed_at,
    )
    .await
    .expect("the successor must take over the expired lease");

    // Fencing: every write the zombie leader could still issue must be refused.
    let stale_heartbeat = store
        .heartbeat(&task_id, leader, &policy, leader_epoch)
        .await
        .expect("stale heartbeat");
    let stale_checkpoint = store
        .checkpoint(&task_id, leader, leader_epoch, &TaskCheckpoint::default())
        .await
        .expect("stale checkpoint");
    let stale_finish = store
        .finish(
            &task_id,
            leader,
            leader_epoch,
            TaskStatus::Completed,
            None,
            &TaskCheckpoint::default(),
        )
        .await
        .expect("stale finish");
    let stale_writes_accepted = usize::from(matches!(
        stale_heartbeat,
        ibis_server::tasks::LeaseCheck::Alive { .. }
    )) + usize::from(matches!(
        stale_checkpoint,
        ibis_server::tasks::LeaseCheck::Alive { .. }
    )) + usize::from(stale_finish);

    let takeover_excess = takeover.saturating_sub(remaining_at_kill);
    println!(
        "[WQ10] H2 failover(lease=10s): leader_epoch={leader_epoch} successor_epoch={new_epoch} \
         remaining_at_kill_ms={} takeover_ms={} takeover_excess_ms={} stale_writes_accepted={stale_writes_accepted}",
        remaining_at_kill.as_millis(),
        takeover.as_millis(),
        takeover_excess.as_millis(),
    );

    assert_eq!(
        stale_writes_accepted, 0,
        "fencing must reject the zombie leader"
    );
    assert_eq!(new_epoch, leader_epoch + 1, "the takeover bumps the epoch");
    assert!(
        takeover <= Duration::from_secs(policy.lease_secs()),
        "takeover {takeover:?} exceeds lease_secs={}",
        policy.lease_secs()
    );
    assert!(
        takeover_excess <= Duration::from_millis(200),
        "takeover exceeded the remaining lease by {takeover_excess:?} (polling budget 200 ms)"
    );

    let finished = store
        .finish(
            &task_id,
            "wq10-successor",
            new_epoch,
            TaskStatus::Completed,
            None,
            &TaskCheckpoint::default(),
        )
        .await
        .expect("successor finish");
    assert!(
        finished,
        "the successor owns the lease and finishes the task"
    );
    let done = store.get(&task_id).await.expect("get done").expect("row");
    assert_eq!(done.status, "completed");

    // -- Part 3: the 2–3 s lease shape from the spec. `TaskPolicy` clamps
    // lease_secs to >= 10 s, so the short lease is seeded with a direct
    // expiry write (the claim/fencing SQL stays the shipped one) and the
    // leader dies right after claiming: no heartbeat ever extends it.
    let short_id = create_task(&store, "wq10-kill-short").await;
    let short_claimed = store
        .claim(&short_id, "wq10-short-leader", &policy)
        .await
        .expect("short claim")
        .expect("task is claimable");
    exec.execute(&format!(
        "UPDATE {short_id} SET lease_expires_at = time::now() + 3s;"
    ))
    .await
    .expect("seed a 3 s lease");
    let short_killed_at = Instant::now();
    let (short_takeover, short_epoch) = wait_for_claim(
        &store,
        &short_id,
        "wq10-short-successor",
        &policy,
        Duration::from_secs(10),
        short_killed_at,
    )
    .await
    .expect("the successor must take over the 3 s lease");
    let short_excess = short_takeover.saturating_sub(Duration::from_secs(3));
    println!(
        "[WQ10] H2 failover(seeded lease=3s): leader_epoch={} successor_epoch={short_epoch} \
         takeover_ms={} takeover_excess_ms={}",
        short_claimed.lease_epoch,
        short_takeover.as_millis(),
        short_excess.as_millis(),
    );
    assert!(
        short_takeover <= Duration::from_millis(3_200),
        "3 s lease takeover {short_takeover:?} exceeds the lease + 200 ms"
    );
    assert!(
        short_excess <= Duration::from_millis(200),
        "3 s lease takeover exceeded the lease by {short_excess:?}"
    );

    cleanup(exec.as_ref(), &db_name).await;
}

/// WQ-10 T3.1: kill the leader *while a consolidation pass is still running*
/// (not after it finished), then prove the successor takes over within the
/// lease and the killed leader cannot write afterwards.
#[tokio::test]
#[ignore = "live SurrealDB 4.0.0 required (IBIS_LIVE_REQUIRED=1)"]
async fn h2_kill_leader_mid_consolidation() {
    let Some((exec, db_name)) = connect_scratch("wq10_midpass").await else {
        return;
    };
    let exec: Arc<dyn Executor> = Arc::new(exec);
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema once");
    let store = Arc::new(DbTaskStore::new(exec.clone()));
    let policy = TaskPolicy::new(10, 1, 3, 30);
    let task_id = create_task(&store, "wq10-midpass").await;

    let leader = "wq10-midpass-leader".to_string();
    let claimed = store
        .claim(&task_id, &leader, &policy)
        .await
        .expect("leader claim")
        .expect("task is claimable");
    let leader_epoch = claimed.lease_epoch;

    // The leader heartbeat (the lease stays alive while the pass runs).
    let heartbeats = Arc::new(AtomicUsize::new(0));
    let stop_heartbeat = CancellationToken::new();
    let heartbeat = tokio::spawn({
        let store = store.clone();
        let task_id = task_id.clone();
        let leader = leader.clone();
        let heartbeats = heartbeats.clone();
        let stop = stop_heartbeat.clone();
        async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(policy.heartbeat_secs()));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = ticker.tick() => {
                        match store.heartbeat(&task_id, &leader, &policy, leader_epoch).await {
                            Ok(ibis_server::tasks::LeaseCheck::Alive { .. }) => {
                                heartbeats.fetch_add(1, Ordering::SeqCst);
                            }
                            _ => break,
                        }
                    }
                }
            }
        }
    });

    // A real pass loop: one checkpoint every 200 ms, 100 items total. The kill
    // lands after a few checkpoints, i.e. mid-consolidation.
    let pass_checkpoints = Arc::new(AtomicUsize::new(0));
    let stop_pass = Arc::new(AtomicBool::new(false));
    let pass = tokio::spawn({
        let store = store.clone();
        let task_id = task_id.clone();
        let leader = leader.clone();
        let checkpoints = pass_checkpoints.clone();
        let stop = stop_pass.clone();
        async move {
            for _ in 0..100 {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let check = store
                    .checkpoint(&task_id, &leader, leader_epoch, &TaskCheckpoint::default())
                    .await;
                if matches!(check, Ok(ibis_server::tasks::LeaseCheck::Alive { .. })) {
                    checkpoints.fetch_add(1, Ordering::SeqCst);
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    });

    wait_until(
        || pass_checkpoints.load(Ordering::SeqCst) >= 5,
        Duration::from_secs(5),
        "mid-pass checkpoints",
    )
    .await;

    let before_kill = store.get(&task_id).await.expect("get").expect("row");
    let expiry = before_kill
        .lease_expires_at
        .expect("lease expiry")
        .into_inner();
    let remaining_at_kill = expiry
        .signed_duration_since(chrono::Utc::now())
        .to_std()
        .unwrap_or_default();
    let killed_at = Instant::now();

    // Crash: the heartbeat stops and the pass is aborted mid-way.
    stop_heartbeat.cancel();
    let _ = heartbeat.await;
    stop_pass.store(true, Ordering::SeqCst);
    pass.abort();
    let _ = pass.await;

    let (takeover, new_epoch) = wait_for_claim(
        &store,
        &task_id,
        "wq10-midpass-successor",
        &policy,
        Duration::from_secs(20),
        killed_at,
    )
    .await
    .expect("the successor must take over the expired mid-pass lease");

    let stale_checkpoint = store
        .checkpoint(&task_id, &leader, leader_epoch, &TaskCheckpoint::default())
        .await
        .expect("stale checkpoint");
    let stale_accepted = matches!(
        stale_checkpoint,
        ibis_server::tasks::LeaseCheck::Alive { .. }
    );
    let takeover_excess = takeover.saturating_sub(remaining_at_kill);
    println!(
        "[WQ10] H2 mid-pass kill: leader_epoch={leader_epoch} successor_epoch={new_epoch} \
         pass_checkpoints={} remaining_at_kill_ms={} takeover_ms={} takeover_excess_ms={} \
         stale_writes_accepted={}",
        pass_checkpoints.load(Ordering::SeqCst),
        remaining_at_kill.as_millis(),
        takeover.as_millis(),
        takeover_excess.as_millis(),
        usize::from(stale_accepted),
    );

    assert!(!stale_accepted, "fencing must reject the killed leader");
    assert_eq!(new_epoch, leader_epoch + 1, "the takeover bumps the epoch");
    assert!(
        takeover <= Duration::from_secs(policy.lease_secs()),
        "takeover {takeover:?} exceeds lease_secs={}",
        policy.lease_secs()
    );
    assert!(
        takeover_excess <= Duration::from_millis(200),
        "takeover exceeded the remaining lease by {takeover_excess:?} (polling budget 200 ms)"
    );

    let finished = store
        .finish(
            &task_id,
            "wq10-midpass-successor",
            new_epoch,
            TaskStatus::Completed,
            None,
            &TaskCheckpoint::default(),
        )
        .await
        .expect("successor finish");
    assert!(
        finished,
        "the successor owns the lease and finishes the task"
    );

    cleanup(exec.as_ref(), &db_name).await;
}
